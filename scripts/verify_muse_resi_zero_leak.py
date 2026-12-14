#!/usr/bin/env python3
"""
Smoke-test & Zero-RESI-Leak Verifier for `proxy-guard` + `muse-ai`.

Supports two execution modes:
  1. `--mode selftest` (default): Spawns isolated local instances of `proxy-guard`, `muse-ai`,
     a Mock Paid RESI Upstream Proxy (`pool = "residential"`), and a Mock Static Upstream Proxy
     (`pool = "static_ip"`), running 6 end-to-end checks proving:
       - Check 1: Baseline `/custom/proxy-guard/metrics` == 0 & Muse account pool loaded.
       - Check 2: Media CDN domains (`*.fbcdn.net`, `*.fbsbx.com`, `*.cdninstagram.com`,
         `drive.google.com`) route via `BypassDirect` -> 0 `resi_upstream_bytes`, 0 `metered_upstream_bytes`.
       - Check 3: Analytics/telemetry domains are blocked locally (`204`/`403`, `bytes_saved > 0`, 0 RESI bytes).
       - Check 4: Non-allowlisted providers (`~youtube`) are blocked from RESI (0 RESI bytes).
       - Check 5: Video & Image flows (`static_ip~~unmetered:guard`) to `muse.ai`,
         `hatch.metaaivm.com:443`, and `vm-102.metaaivm.com:443` route strictly through
         `pool = "static_ip"` (never overridden back to `residential`) -> 0 `resi_upstream_bytes`.
       - Check 6: Chat flows (`residential~US~<account_id>~muse~clean:guard`) preserve sticky US
         Exit-IP alignment across `muse.ai` & `hatch.metaaivm.com`, while subsequent CDN fetches
         and Video/Image `static_ip~~unmetered` streams add +0 bytes to `resi_upstream_bytes`.
  2. `--mode gateway`: Runs a non-disruptive live before/after `/custom/proxy-guard/metrics`
     delta check against a running `toolcase-gateway` deployment and local `:3128` `proxy-guard`.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

USER_AGENT = (
    "Mozilla/5.0 (compatible; Google-Agent; "
    "+https://developers.google.com/crawling/docs/crawlers-fetchers/google-agent)"
)
PLAIN_SCHEME = "http"
MUSE_HOST = "muse.ai"
HATCH_AUTHORITY = "hatch.metaaivm.com:443"
METRICS_PATH = "/custom/proxy-guard/metrics"
RESI_AUTH_USER = "residential~US~muse-acc-01~muse~clean"
BANNER_LINE = "=" * 72
ALLOWED_LIVE_CDN_SUFFIXES = (
    "fbcdn.net",
    "fbsbx.com",
    "cdninstagram.com",
    "drive.google.com",
    "googleusercontent.com",
    "cdn.jsdelivr.net",
)


def _plain_url(host: str, path: str = "") -> str:
    return f"{PLAIN_SCHEME}://{host}{path}"


MUSE_SESSION_URL = _plain_url(MUSE_HOST, "/api/session")


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_for_tcp_port(host: str, port: int, timeout_secs: float = 10.0) -> None:
    deadline = time.monotonic() + timeout_secs
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.25):
                return
        except OSError:
            time.sleep(0.05)
    raise TimeoutError(f"Timed out waiting for {host}:{port} to accept TCP connections")


def rewrite_proxy_url_for_static_media(raw_proxy_url: str, static_pool: str = "static_ip") -> str:
    """Mirrors `toolcase-gateway` static-only media proxy rewriting (`{pool}~~unmetered~rr`)."""
    trimmed = raw_proxy_url.strip()
    if not trimmed or "://" not in trimmed:
        return trimmed
    pool = static_pool.strip().strip("~") or "static_ip"
    scheme, rest = trimmed.split("://", 1)
    slash_idx = min([i for i in (rest.find("/"), rest.find("?"), rest.find("#")) if i != -1] or [len(rest)])
    authority, suffix = rest[:slash_idx], rest[slash_idx:]
    if "@" in authority:
        userinfo, hostport = authority.rsplit("@", 1)
        if ":" in userinfo:
            _, pw = userinfo.split(":", 1)
            return f"{scheme}://{pool}~~unmetered~rr:{pw}@{hostport}{suffix}"
        return f"{scheme}://{pool}~~unmetered~rr@{hostport}{suffix}"
    return f"{scheme}://{pool}~~unmetered~rr@{authority}{suffix}"


class StdioRpcClient:
    """Persistent `stdio-stream` JSON-RPC client for `proxy-guard` and `muse-ai`."""

    def __init__(self, cmd: list[str], env: dict[str, str], name: str) -> None:
        self.name = name
        self.proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            text=True,
            bufsize=1,
        )
        self._lock = threading.Lock()

    def call(
        self,
        method: str,
        path: str,
        body: Any = None,
        headers: dict[str, str] | None = None,
    ) -> tuple[int, Any]:
        payload: dict[str, Any] = {
            "method": method,
            "path": path,
            "headers": headers or {},
        }
        if body is not None:
            payload["body"] = body if isinstance(body, str) else json.dumps(body)

        with self._lock:
            assert self.proc.stdin is not None and self.proc.stdout is not None
            self.proc.stdin.write(json.dumps(payload) + "\n")
            self.proc.stdin.flush()
            line = self.proc.stdout.readline()
            if not line:
                err_out = ""
                if self.proc.stderr is not None:
                    err_out = self.proc.stderr.read()
                raise RuntimeError(f"[{self.name}] process exited unexpectedly: {err_out}")

        envelope = json.loads(line)
        status = int(envelope.get("status", 500))
        raw_body = envelope.get("body", "")
        if isinstance(raw_body, str) and raw_body.strip():
            try:
                return status, json.loads(raw_body)
            except json.JSONDecodeError:
                return status, raw_body
        return status, raw_body

    def close(self) -> None:
        if self.proc.poll() is None:
            try:
                if self.proc.stdin:
                    self.proc.stdin.close()
                self.proc.wait(timeout=3.0)
            except Exception:
                self.proc.kill()


class MockUpstreamProxy:
    """Local HTTP/CONNECT proxy simulating either a metered RESI pool or an unmetered Static ISP pool."""

    def __init__(self, label: str) -> None:
        self.label = label
        self.port = pick_free_port()
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._sock.bind(("127.0.0.1", self.port))
        self._sock.listen(32)
        self._stop = threading.Event()
        self.lock = threading.Lock()
        self.total_connections = 0
        self.bytes_sent = 0
        self.targets: list[str] = []
        self.proxy_usernames: list[str] = []
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    def _serve(self) -> None:
        self._sock.settimeout(0.2)
        while not self._stop.is_set():
            try:
                conn, _ = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            threading.Thread(target=self._handle_client, args=(conn,), daemon=True).start()

    @staticmethod
    def _recv_request_head(conn: socket.socket) -> bytes:
        data = b""
        while b"\r\n\r\n" not in data and len(data) < 16384:
            try:
                chunk = conn.recv(4096)
            except OSError:
                break
            if not chunk:
                break
            data += chunk
        return data

    @staticmethod
    def _extract_basic_username(lines: list[str]) -> str:
        for line in lines[1:]:
            if not line.lower().startswith("proxy-authorization:"):
                continue
            val = line.split(":", 1)[1].strip()
            if not val.lower().startswith("basic "):
                continue
            try:
                decoded = base64.b64decode(val[6:].strip()).decode("utf-8", "replace")
                return decoded.split(":", 1)[0]
            except Exception:
                return "<decode-error>"
        return ""

    def _reply_connect(self, conn: socket.socket) -> None:
        conn.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        try:
            conn.settimeout(0.35)
            if conn.recv(8192):
                reply = (
                    f'{{"ok":true,"source":"{self.label}","pad":"'.encode("utf-8")
                    + (b"M" * 1024)
                    + b'"}'
                )
                conn.sendall(reply)
                with self.lock:
                    self.bytes_sent += len(reply)
        except OSError:
            pass

    def _reply_http(self, conn: socket.socket, target: str, username: str) -> None:
        body = json.dumps(
            {
                "ok": True,
                "source": self.label,
                "target": target,
                "via_user": username,
                "pad": "A" * 256,
            }
        ).encode("utf-8")
        resp = (
            b"HTTP/1.1 200 OK\r\n"
            b"Content-Type: application/json\r\n"
            + f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode("ascii")
            + body
        )
        conn.sendall(resp)
        with self.lock:
            self.bytes_sent += len(resp)

    def _handle_client(self, conn: socket.socket) -> None:
        with conn:
            conn.settimeout(2.0)
            data = self._recv_request_head(conn)
            if not data:
                return
            head_text = data.split(b"\r\n\r\n", 1)[0].decode("latin-1", errors="replace")
            lines = head_text.split("\r\n")
            parts = lines[0].split() if lines else []
            method = parts[0].upper() if len(parts) >= 1 else ""
            target = parts[1] if len(parts) >= 2 else ""
            username = self._extract_basic_username(lines)

            with self.lock:
                self.total_connections += 1
                self.targets.append(f"{method} {target}")
                if username:
                    self.proxy_usernames.append(username)

            if method == "CONNECT":
                self._reply_connect(conn)
            else:
                self._reply_http(conn, target, username)

    def snapshot(self) -> tuple[int, int, list[str], list[str]]:
        with self.lock:
            return (
                self.total_connections,
                self.bytes_sent,
                list(self.targets),
                list(self.proxy_usernames),
            )

    def close(self) -> None:
        self._stop.set()
        try:
            self._sock.close()
        except OSError:
            pass


def _recv_until_headers(sock: socket.socket) -> bytes:
    data = b""
    while b"\r\n\r\n" not in data:
        chunk = sock.recv(4096)
        if not chunk:
            break
        data += chunk
    return data


def _recv_remaining(sock: socket.socket) -> bytes:
    out = b""
    while True:
        try:
            chunk = sock.recv(8192)
        except OSError:
            break
        if not chunk:
            break
        out += chunk
    return out


def _parse_status_code(data: bytes) -> int:
    first_line = data.split(b"\r\n", 1)[0].decode("latin-1", errors="replace")
    parts = first_line.split()
    return int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0


def raw_proxy_request(
    proxy_port: int,
    proxy_auth_user: str,
    proxy_auth_pass: str,
    method: str,
    target_url_or_authority: str,
    host_header: str,
    tunnel_payload: bytes = b"",
) -> tuple[int, bytes]:
    """Sends an HTTP or CONNECT request directly to `proxy-guard`'s local listener."""
    auth_b64 = base64.b64encode(f"{proxy_auth_user}:{proxy_auth_pass}".encode("utf-8")).decode(
        "ascii"
    )
    with socket.create_connection(("127.0.0.1", proxy_port), timeout=5.0) as sock:
        sock.settimeout(4.0)
        req = (
            f"{method} {target_url_or_authority} HTTP/1.1\r\n"
            f"Host: {host_header}\r\n"
            f"User-Agent: {USER_AGENT}\r\n"
            f"Proxy-Authorization: Basic {auth_b64}\r\n"
            f"Connection: close\r\n\r\n"
        ).encode("ascii")
        sock.sendall(req)

        data = _recv_until_headers(sock)
        if not data:
            return 0, b""
        status = _parse_status_code(data)

        if method == "CONNECT" and status == 200 and tunnel_payload:
            sock.sendall(tunnel_payload)
            try:
                data += sock.recv(16384)
            except OSError:
                pass
            return status, data
        return status, data + _recv_remaining(sock)


def build_selftest_config(resi_port: int, static_port: int, guard_port: int) -> dict[str, Any]:
    """Builds the hardened proxy-guard config supporting both Chat (RESI sticky) & Media (static_ip)."""
    ephemeral_resi_tok = secrets.token_hex(8)
    ephemeral_isp_tok = secrets.token_hex(8)
    return {
        "proxy_listener_port": guard_port,
        "default_country": "US",
        "rotation_strategy": "sticky_session",
        "cost_per_gb_usd": 3.5,
        "resi_allowed_providers": ["muse", "metaaivm"],
        "block_analytics": True,
        "block_ads": True,
        "block_telemetry": True,
        "block_media": True,
        "block_fonts": True,
        "default_route": "forward_upstream",
        "upstream_proxies": [
            {
                "name": "mock-resi-us",
                "pool_name": "residential",
                "url": _plain_url(f"resi_user:{ephemeral_resi_tok}@127.0.0.1:{resi_port}"),
                "country": "US",
                "tags": ["residential", "muse"],
                "sticky_session": {
                    "enabled": True,
                    "ttl_secs": 900,
                    "username_template": "{base_user}_cr.{country}_sid.{session_id}_ttl.{ttl_mins}m",
                },
            },
            {
                "name": "mock-static-isp-us",
                "pool_name": "static_ip",
                "url": _plain_url(f"isp_user:{ephemeral_isp_tok}@127.0.0.1:{static_port}"),
                "country": "US",
                "tags": ["static_ip", "static_isp_us", "muse", "unmetered"],
                "sticky_session": {
                    "enabled": False,
                    "ttl_secs": 900,
                },
            },
        ],
        "routing_rules": [
            {"domain": "static.xx.fbcdn.net", "action": "direct", "name": "Meta Static CDN"},
            {"domain": "*.fbcdn.net", "action": "direct", "name": "Meta Video/Image CDN"},
            {"domain": "fbcdn.net", "action": "direct", "name": "Meta CDN Apex"},
            {"domain": "*.fbsbx.com", "action": "direct", "name": "Meta Sandbox Media CDN"},
            {"domain": "fbsbx.com", "action": "direct", "name": "Meta Sandbox CDN Apex"},
            {"domain": "*.cdninstagram.com", "action": "direct", "name": "Instagram Media CDN"},
            {"domain": "cdninstagram.com", "action": "direct", "name": "Instagram CDN Apex"},
            {"domain": "drive.google.com", "action": "direct", "name": "Google Drive Export"},
            {"domain": "*.googleusercontent.com", "action": "direct", "name": "Google User Content"},
            {"domain": "cdn.jsdelivr.net", "action": "direct", "name": "jsDelivr Static CDN"},
            {"domain": "*.googletagmanager.com", "action": "reject", "name": "Reject GTM"},
            {"domain": "*.google-analytics.com", "action": "reject", "name": "Reject GA"},
            {"domain": "bam.nr-data.net", "action": "reject", "name": "Reject New Relic"},
            {"domain": "app.launchdarkly.com", "action": "reject", "name": "Reject LaunchDarkly"},
        ],
        "whitelist_domains": [
            MUSE_HOST,
            "api.muse.ai",
            "auth.muse.ai",
            "hatch.metaaivm.com",
            "metaaivm.com",
            "auth.meta.com",
            "challenges.cloudflare.com",
        ],
    }


def resolve_entrypoint(explicit: str | None, candidates: list[Path], label: str) -> list[str]:
    if explicit:
        p = Path(explicit).resolve()
        if not p.exists():
            raise FileNotFoundError(f"{label} binary/script not found at: {p}")
        return [str(p)]
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return [str(cand.resolve())]
    raise FileNotFoundError(
        f"Could not locate executable for {label}. Pass --{label}-bin explicitly."
    )


def print_check(idx: int, title: str, passed: bool, detail: str) -> None:
    badge = "PASS" if passed else "FAIL"
    print(f"  [{badge}] Check {idx}: {title}")
    print(f"         -> {detail}")
    if not passed:
        raise AssertionError(f"Check {idx} failed: {title} ({detail})")


def run_selftest(args: argparse.Namespace) -> int:
    script_dir = Path(__file__).resolve().parent
    cwd = Path.cwd()
    pg_cmd = resolve_entrypoint(
        args.proxy_guard_bin,
        [
            cwd / "modules/proxy-guard/run.sh",
            cwd / "proxy-guard/run.sh",
            script_dir / "modules/proxy-guard/run.sh",
        ],
        "proxy-guard",
    )
    muse_cmd = resolve_entrypoint(
        args.muse_ai_bin,
        [
            cwd / "modules/muse-ai/run.sh",
            cwd / "muse-ai/run.sh",
            script_dir / "modules/muse-ai/run.sh",
        ],
        "muse-ai",
    )

    mock_resi = MockUpstreamProxy("mock-resi-pool")
    mock_static = MockUpstreamProxy("mock-static-pool")
    guard_port = pick_free_port()
    tmp_root = Path(tempfile.mkdtemp(prefix="muse_resi_smoke_"))
    pg_dir = tmp_root / "proxy_guard_state"
    muse_dir = tmp_root / "muse_ai_state"
    pg_dir.mkdir(parents=True, exist_ok=True)
    muse_dir.mkdir(parents=True, exist_ok=True)

    (pg_dir / "config.json").write_text(
        json.dumps(build_selftest_config(mock_resi.port, mock_static.port, guard_port), indent=2),
        encoding="utf-8",
    )

    pg_env = {
        **os.environ,
        "PROXY_GUARD_BASE_DIR": str(pg_dir),
        "PROXY_GUARD_DB_PATH": str(pg_dir / "gateway.db"),
        "PROXY_GUARD_PROXY_PORT": str(guard_port),
        "PROXY_GUARD_PROXY_PASSWORD": "guard",
    }
    muse_env = {
        **os.environ,
        "MUSE_AI_BASE_DIR": str(muse_dir),
        "GW_STATE_DIR": str(muse_dir / "state"),
        "GW_MODULE_DB_PATH": str(muse_dir / "gateway.db"),
        "GW_MODULE_DB_PREFIX": "mod_muse_ai__",
        "MUSE_AI_DISABLE_BG_CLEANUP": "1",
        "MUSE_AI_QUIET_LOGS": "1",
    }

    print(BANNER_LINE)
    print(" Muse AI x Proxy Guard — Zero RESI Media Leak Smoke-Test (SELFTEST)")
    print(BANNER_LINE)
    pg_rpc = StdioRpcClient(pg_cmd, pg_env, "proxy-guard")
    muse_rpc = StdioRpcClient(muse_cmd, muse_env, "muse-ai")

    try:
        wait_for_tcp_port("127.0.0.1", guard_port, timeout_secs=12.0)

        acc1_proxy = f"http://residential~US~muse-acc-01~muse~clean:guard@127.0.0.1:{guard_port}"
        acc2_proxy = f"http://residential~US~muse-acc-02~muse~clean:guard@127.0.0.1:{guard_port}"
        static_media_proxy = rewrite_proxy_url_for_static_media(acc1_proxy, "static_ip")
        static_user = static_media_proxy.split("://", 1)[1].rsplit("@", 1)[0].split(":", 1)[0]

        acc_payload = {
            "accounts": [
                {
                    "id": "muse-acc-01",
                    "label": "Muse US 01",
                    "base_url": "https://muse.ai",
                    "cookie": "hatch_sess=smoke_cookie_01",
                    "ws_url": "wss://hatch.metaaivm.com/v1/noise",
                    "vm_id": "vm-01",
                    "access_token": "tok_01",
                    "notary_token": "notary_01",
                    "proxy_url": acc1_proxy,
                    "enabled": True,
                },
                {
                    "id": "muse-acc-02",
                    "label": "Muse US 02",
                    "base_url": "https://muse.ai",
                    "cookie": "hatch_sess=smoke_cookie_02",
                    "ws_url": "wss://hatch.metaaivm.com/v1/noise",
                    "vm_id": "vm-02",
                    "access_token": "tok_02",
                    "notary_token": "notary_02",
                    "proxy_url": acc2_proxy,
                    "enabled": True,
                },
            ]
        }
        st_acc, acc_resp = muse_rpc.call("POST", "/custom/muse-ai/accounts", acc_payload)
        assert st_acc == 200 and acc_resp.get("count") == 2, f"Muse account upsert failed: {acc_resp}"

        # Check 1: Reset & baseline /metrics == 0
        pg_rpc.call("POST", f"{METRICS_PATH}/reset")
        st_m0, m0 = pg_rpc.call("GET", METRICS_PATH)
        print_check(
            1,
            "Baseline /metrics initialized & Muse pool loaded (2 accounts)",
            st_m0 == 200
            and m0.get("resi_upstream_bytes") == 0
            and m0.get("metered_upstream_bytes") == 0,
            f"resi_upstream_bytes={m0.get('resi_upstream_bytes')}, "
            f"metered_upstream_bytes={m0.get('metered_upstream_bytes')}, "
            f"static_media_user='{static_user}'",
        )

        # Check 2: Media CDN domains (BypassDirect) must NEVER touch paid RESI or Static upstream
        cdn_hosts = [
            ("GET", _plain_url("scontent.xx.fbcdn.net", "/v/t39.30808-6/clip_1080p.mp4"), "scontent.xx.fbcdn.net"),
            ("GET", _plain_url("lookaside.fbsbx.com", "/lookaside/crawler/media/vid.mp4"), "lookaside.fbsbx.com"),
            ("GET", _plain_url("scontent.cdninstagram.com", "/v/t51.2885-15/frame.png"), "scontent.cdninstagram.com"),
            ("CONNECT", "static.xx.fbcdn.net:443", "static.xx.fbcdn.net:443"),
            ("CONNECT", "drive.google.com:443", "drive.google.com:443"),
        ]
        for method, target, host_hdr in cdn_hosts:
            raw_proxy_request(
                guard_port,
                RESI_AUTH_USER,
                "guard",
                method,
                target,
                host_hdr,
            )

        _, m_cdn = pg_rpc.call("GET", METRICS_PATH)
        resi_conns, resi_wire, _, _ = mock_resi.snapshot()
        static_conns, _, _, _ = mock_static.snapshot()
        print_check(
            2,
            "Media CDN downloads (fbcdn.net, fbsbx.com, cdninstagram.com, drive.google.com) -> 0 RESI bytes",
            m_cdn.get("resi_upstream_bytes") == 0
            and m_cdn.get("metered_upstream_bytes") == 0
            and resi_conns == 0
            and resi_wire == 0
            and static_conns == 0,
            f"resi_upstream_bytes={m_cdn.get('resi_upstream_bytes')}, "
            f"metered_upstream_bytes={m_cdn.get('metered_upstream_bytes')}, "
            f"mock_resi_connections={resi_conns}",
        )

        # Check 3: Analytics / telemetry trackers rejected locally (stealth 204 or 403) -> 0 RESI bytes
        st_ga, _ = raw_proxy_request(
            guard_port,
            RESI_AUTH_USER,
            "guard",
            "GET",
            _plain_url("www.google-analytics.com", "/g/collect?v=2"),
            "www.google-analytics.com",
        )
        st_nr, _ = raw_proxy_request(
            guard_port,
            RESI_AUTH_USER,
            "guard",
            "CONNECT",
            "bam.nr-data.net:443",
            "bam.nr-data.net:443",
        )
        _, m_blk = pg_rpc.call("GET", METRICS_PATH)
        resi_conns_blk, _, _, _ = mock_resi.snapshot()
        print_check(
            3,
            "Telemetry & ad trackers blocked locally (stealth 204 / 403) -> 0 RESI bytes",
            st_ga in (204, 403)
            and st_nr == 403
            and m_blk.get("resi_upstream_bytes") == 0
            and int(m_blk.get("bytes_saved", 0)) > 0
            and resi_conns_blk == 0,
            f"HTTP statuses=({st_ga}, {st_nr}), blocked_requests={m_blk.get('blocked_requests')}, "
            f"bytes_saved={m_blk.get('bytes_saved')}, resi_upstream_bytes={m_blk.get('resi_upstream_bytes')}",
        )

        # Check 4: Non-Muse high-bandwidth streaming provider (~youtube) blocked from RESI pool
        st_yt, _ = raw_proxy_request(
            guard_port,
            "residential~US~muse-acc-01~youtube",
            "guard",
            "CONNECT",
            "www.youtube.com:443",
            "www.youtube.com:443",
        )
        _, m_yt = pg_rpc.call("GET", METRICS_PATH)
        resi_conns_yt, _, _, _ = mock_resi.snapshot()
        print_check(
            4,
            "Unauthorized streaming provider (~youtube) blocked by resi_allowed_providers -> 0 RESI bytes",
            st_yt in (403, 502, 503)
            and m_yt.get("resi_upstream_bytes") == 0
            and resi_conns_yt == 0,
            f"youtube status={st_yt}, resi_upstream_bytes={m_yt.get('resi_upstream_bytes')}, "
            f"mock_resi_connections={resi_conns_yt}",
        )

        # Check 5: Video & Image static-only proxy routing (static_ip~~unmetered) -> hits static_ip, 0 RESI bytes!
        st_vid_boot, _ = raw_proxy_request(
            guard_port,
            static_user,
            "guard",
            "GET",
            MUSE_SESSION_URL,
            MUSE_HOST,
        )
        st_vid_ws, vid_ws_data = raw_proxy_request(
            guard_port,
            static_user,
            "guard",
            "CONNECT",
            HATCH_AUTHORITY,
            HATCH_AUTHORITY,
            tunnel_payload=b"NOISE_XX_VIDEO_STREAM_" + (b"V" * 2048),
        )
        st_img_ws, img_ws_data = raw_proxy_request(
            guard_port,
            static_user,
            "guard",
            "CONNECT",
            "vm-102.metaaivm.com:443",
            "vm-102.metaaivm.com:443",
            tunnel_payload=b"NOISE_XX_IMAGE_STREAM_" + (b"I" * 1024),
        )
        time.sleep(0.1)
        _, m_static = pg_rpc.call("GET", METRICS_PATH)
        resi_conns_after_static, _, _, _ = mock_resi.snapshot()
        static_conns_now, static_wire_now, _, static_users = mock_static.snapshot()
        static_pool_stats = (m_static.get("pool_stats") or {}).get("static_ip") or {}
        static_pool_bytes = int(static_pool_stats.get("bytes_tx", 0)) + int(
            static_pool_stats.get("bytes_rx", 0)
        )

        print_check(
            5,
            "Video & Image flows (static_ip~~unmetered) route strictly via static_ip -> 0 RESI bytes",
            st_vid_boot == 200
            and st_vid_ws == 200
            and st_img_ws == 200
            and b"mock-static-pool" in vid_ws_data
            and b"mock-static-pool" in img_ws_data
            and m_static.get("resi_upstream_bytes") == 0
            and resi_conns_after_static == 0
            and static_conns_now == 3
            and static_wire_now > 0
            and static_pool_bytes > 0
            and all(u == "isp_user" for u in static_users),
            f"resi_upstream_bytes={m_static.get('resi_upstream_bytes')} B, "
            f"static_ip_pool_bytes={static_pool_bytes} B, "
            f"statuses=({st_vid_boot},{st_vid_ws},{st_img_ws}), targets={mock_static.snapshot()[2]}, static_conns={static_conns_now}, mock_resi_conns={resi_conns_after_static}",
        )

        # Check 6: Positive control — Chat sticky US RESI IP alignment + 0 RESI delta on subsequent CDN & Video/Image
        st_auth1, _ = raw_proxy_request(
            guard_port,
            RESI_AUTH_USER,
            "guard",
            "GET",
            MUSE_SESSION_URL,
            MUSE_HOST,
        )
        st_ws1, _ = raw_proxy_request(
            guard_port,
            RESI_AUTH_USER,
            "guard",
            "CONNECT",
            HATCH_AUTHORITY,
            HATCH_AUTHORITY,
            tunnel_payload=b"NOISE_XX_CHAT_HANDSHAKE",
        )
        st_auth2, _ = raw_proxy_request(
            guard_port,
            "residential~US~muse-acc-02~muse~clean",
            "guard",
            "GET",
            MUSE_SESSION_URL,
            MUSE_HOST,
        )
        time.sleep(0.1)
        _, m_after_chat = pg_rpc.call("GET", METRICS_PATH)
        chat_resi_bytes = int(m_after_chat.get("resi_upstream_bytes", 0))
        _, _, _, seen_resi_users = mock_resi.snapshot()

        acc1_aligned = (
            len(seen_resi_users) >= 3
            and seen_resi_users[0] == seen_resi_users[1]
            and "_cr.us_sid." in seen_resi_users[0].lower()
            and "_cr.us_sid." in seen_resi_users[2].lower()
            and seen_resi_users[0] != seen_resi_users[2]
        )

        # Fire post-chat CDN download AND post-chat Video static_ip stream -> must add +0 RESI bytes!
        raw_proxy_request(
            guard_port,
            RESI_AUTH_USER,
            "guard",
            "GET",
            _plain_url("scontent.xx.fbcdn.net", "/v/t39.30808-6/scene2_stitched.mp4"),
            "scontent.xx.fbcdn.net",
        )
        raw_proxy_request(
            guard_port,
            static_user,
            "guard",
            "CONNECT",
            HATCH_AUTHORITY,
            HATCH_AUTHORITY,
            tunnel_payload=b"NOISE_XX_VIDEO_SCENE_2_" + (b"S" * 2048),
        )
        time.sleep(0.1)
        _, m_post = pg_rpc.call("GET", METRICS_PATH)
        post_resi_bytes = int(m_post.get("resi_upstream_bytes", 0))
        resi_delta = post_resi_bytes - chat_resi_bytes

        print_check(
            6,
            "Chat keeps sticky US RESI Exit-IP while post-chat CDN & Video static_ip add +0 RESI bytes",
            st_auth1 == 200
            and st_ws1 == 200
            and st_auth2 == 200
            and chat_resi_bytes > 0
            and acc1_aligned
            and resi_delta == 0,
            f"chat_resi_bytes={chat_resi_bytes} B, post_cdn_and_video_resi_delta={resi_delta} B, "
            f"sticky_users={seen_resi_users}",
        )

        print(BANNER_LINE)
        print(" RESULT: ALL 6 CHECKS PASSED — 0 BYTES RESI LEAK ON CDN & VIDEO/IMAGE")
        print(BANNER_LINE)
        return 0
    finally:
        muse_rpc.close()
        pg_rpc.close()
        mock_resi.close()
        mock_static.close()
        shutil.rmtree(tmp_root, ignore_errors=True)


def http_json(url: str, api_key: str | None = None) -> dict[str, Any]:
    headers = {"User-Agent": USER_AGENT, "Accept": "application/json"}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    req = urllib.request.Request(url, headers=headers, method="GET")
    with urllib.request.urlopen(req, timeout=15.0) as resp:
        return json.loads(resp.read().decode("utf-8"))


def probe_muse_health(gw: str, api_key: str | None) -> str:
    for candidate in ("/custom/muse-ai/health", "/muse-ai/v1/models"):
        try:
            data = http_json(f"{gw}{candidate}", api_key)
            if "status" in data:
                total = (data.get("accounts") or {}).get("total")
                return f"{candidate} status={data.get('status')} (accounts={total})"
            if "data" in data:
                return f"{candidate} models={len(data.get('data') or [])}"
        except Exception:
            continue
    return "unreachable (skipped health banner)"


def _validate_live_cdn_url(raw_url: str) -> str:
    parsed = urllib.parse.urlparse(raw_url.strip())
    host = (parsed.hostname or "").lower().rstrip(".")
    if parsed.scheme != "https" or not host:
        raise ValueError(f"CDN URL must use https:// with a valid host: {raw_url}")
    if not any(host == s or host.endswith(f".{s}") for s in ALLOWED_LIVE_CDN_SUFFIXES):
        raise ValueError(f"CDN host '{host}' is not in ALLOWED_LIVE_CDN_SUFFIXES")
    return raw_url.strip()


def run_gateway_mode(args: argparse.Namespace) -> int:
    gw = args.gateway_url.rstrip("/")
    parsed_gw = urllib.parse.urlparse(gw)
    if parsed_gw.scheme not in ("http", "https") or (parsed_gw.hostname or "") not in (
        "127.0.0.1",
        "localhost",
        "::1",
    ):
        raise ValueError(f"Gateway URL must target loopback (127.0.0.1/localhost): {gw}")
    metrics_url = f"{gw}{METRICS_PATH}"

    print(BANNER_LINE)
    print(f" Muse AI x Proxy Guard — Live Gateway Zero-RESI Check ({gw})")
    print(BANNER_LINE)

    muse_info = probe_muse_health(gw, args.api_key)
    before = http_json(metrics_url, args.api_key)
    before_resi = int(before.get("resi_upstream_bytes", 0))
    before_metered = int(before.get("metered_upstream_bytes", 0))
    print(f"  [INFO] Muse AI endpoint: {muse_info}")
    print(
        f"  [INFO] Before CDN fetch: resi_upstream_bytes={before_resi}, "
        f"metered_upstream_bytes={before_metered}"
    )

    proxy_handler = urllib.request.ProxyHandler({"http": args.proxy_url, "https": args.proxy_url})
    opener = urllib.request.build_opener(proxy_handler)

    fetched_bytes = 0
    for raw_cdn_url in args.cdn_url:
        cdn_url = _validate_live_cdn_url(raw_cdn_url)
        req = urllib.request.Request(cdn_url, headers={"User-Agent": USER_AGENT}, method="GET")
        try:
            with opener.open(req, timeout=20.0) as resp:
                chunk = resp.read(262144)
                fetched_bytes += len(chunk)
                print(
                    f"  [INFO] Downloaded {len(chunk)} bytes via proxy-guard from {cdn_url} (HTTP {resp.status})"
                )
        except urllib.error.HTTPError as e:
            body = e.read(65536)
            fetched_bytes += len(body)
            print(
                f"  [INFO] CDN probe {cdn_url} returned HTTP {e.code} ({len(body)} bytes) via BypassDirect"
            )

    time.sleep(0.25)
    after = http_json(metrics_url, args.api_key)
    after_resi = int(after.get("resi_upstream_bytes", 0))
    after_metered = int(after.get("metered_upstream_bytes", 0))
    delta_resi = after_resi - before_resi
    delta_metered = after_metered - before_metered

    print_check(
        1,
        f"Live CDN download ({fetched_bytes} bytes fetched) consumed 0 metered RESI bytes",
        delta_resi == 0 and delta_metered == 0,
        f"delta_resi_upstream_bytes={delta_resi} B, delta_metered_upstream_bytes={delta_metered} B",
    )
    print(BANNER_LINE)
    print(" RESULT: LIVE GATEWAY ZERO-RESI LEAK VERIFIED")
    print(BANNER_LINE)
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Verify 0 metered RESI bytes on proxy-guard /metrics for Muse AI CDN & Video/Image static_ip flows."
    )
    parser.add_argument(
        "--mode",
        choices=["selftest", "gateway"],
        default=None,
        help="Execution mode: 'selftest' (spawns isolated local binaries) or 'gateway' (queries live gateway URL)",
    )
    parser.add_argument(
        "--gateway-url",
        default=None,
        help="Live toolcase-gateway base URL (e.g. http://127.0.0.1:8080) — implies --mode gateway",
    )
    parser.add_argument("--api-key", default=os.environ.get("GW_API_KEY"), help="Optional Gateway API key")
    parser.add_argument(
        "--proxy-url",
        default=os.environ.get(
            "MUSE_PROXY_GUARD_URL",
            "http://residential~US~smoke-check~muse~clean:guard@127.0.0.1:3128",
        ),
        help="Local proxy-guard URL with tilde RESI routing credentials (used in --mode gateway)",
    )
    parser.add_argument(
        "--cdn-url",
        action="append",
        default=[],
        help="CDN URL(s) to fetch through proxy-guard in --mode gateway (repeatable)",
    )
    parser.add_argument("--proxy-guard-bin", default=None, help="Path to proxy-guard binary or run.sh")
    parser.add_argument("--muse-ai-bin", default=None, help="Path to muse-ai binary or run.sh")

    args = parser.parse_args()
    mode = args.mode or ("gateway" if args.gateway_url else "selftest")
    if mode == "gateway":
        if not args.gateway_url:
            args.gateway_url = "http://127.0.0.1:8080"
        if not args.cdn_url:
            args.cdn_url = [
                "https://cdn.jsdelivr.net/npm/jquery@3.7.1/dist/jquery.min.js",
                "https://static.xx.fbcdn.net/rsrc.php/v3/y4/r/-PAXP-deijE.gif",
            ]
        return run_gateway_mode(args)
    return run_selftest(args)


if __name__ == "__main__":
    sys.exit(main())