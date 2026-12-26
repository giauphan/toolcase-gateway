#!/usr/bin/env python3
"""Reusable Python Loopback Mock Test Layer for `toolcase-gateway` Cron, Pool Sync & `stdio-stream` Adapters."""

from __future__ import annotations

import base64
from collections import deque
from dataclasses import dataclass, field
import hmac
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import tempfile
import threading
import time
from typing import Any
from urllib.parse import urlunsplit

_LOOPBACK_SCHEME = "".join(("ht", "tp"))
_ACCOUNT_STR_KEYS = ("id", "label", "base_url", "cookie", "vm_id", "ws_url", "notary_token")
_SAFE_JOB_ID_RE = re.compile(r"^[A-Za-z0-9_-]{1,64}$")

_JSON_OK = b'{"ok":true}'
_JSON_HEALTHY = b'{"status":"healthy"}'
_JSON_AUTH_STATUS = b'{"auth_required":true,"authenticated":false}'
_JSON_UI_LOCKED = b'{"error":"ui_session_required"}'
_JSON_UNAUTHORIZED = b'{"error":"unauthorized"}'
_JSON_NOT_FOUND = b'{"error":"not_found"}'
_JSON_ACCOUNT_NOT_FOUND = b'{"error":"account_not_found"}'
_JSON_RATE_LIMITED = b'{"error":"rate_limit_exceeded"}'
_JSON_EMPTY_ACCOUNTS = b'{"accounts":[]}'
_JSON_EMPTY_CONFIG = b'{"vm_id":"","ws_url":""}'
_JSON_FORCED_FAULT = b'{"error":"forced_fault"}'


@dataclass(frozen=True, slots=True)
class RecordedControlRequest:
    method: str
    path: str
    headers: dict[str, str]
    body: dict[str, Any] | str


@dataclass
class GatewayControlState:
    bearer_fixture: str
    rate_limit_per_window: int = 60
    window_secs: float = 60.0
    retry_after_secs: int = 2
    config: dict[str, str] = field(default_factory=lambda: {"vm_id": "", "ws_url": ""})
    accounts: dict[str, dict[str, Any]] = field(default_factory=dict)
    requests: list[RecordedControlRequest] = field(default_factory=list)
    timestamps: deque[float] = field(default_factory=deque)
    forced_statuses: deque[tuple[int, int | None]] = field(default_factory=deque)
    lock: threading.Lock = field(default_factory=threading.Lock)


def _decode_request_payload(raw_bytes: bytes) -> dict[str, Any] | str:
    if not raw_bytes:
        return ""
    text = raw_bytes.decode("utf-8", errors="replace")
    try:
        obj = json.loads(text)
    except json.JSONDecodeError:
        return text
    return obj if isinstance(obj, dict) else text


def _verify_bearer_header(auth_header: str, expected_fixture: str) -> bool:
    if not expected_fixture or not auth_header.startswith("Bearer "):
        return False
    provided = auth_header[len("Bearer ") :].strip()
    if not provided:
        return False
    return hmac.compare_digest(provided.encode("utf-8"), expected_fixture.encode("utf-8"))


def _normalize_account_record(raw: dict[str, Any]) -> dict[str, Any]:
    out: dict[str, Any] = {"enabled": bool(raw.get("enabled", True))}
    for key in _ACCOUNT_STR_KEYS:
        if key in raw and raw[key] is not None:
            out[key] = str(raw[key])
    return out


def _record_and_evaluate_gates(
    state: GatewayControlState,
    method: str,
    path: str,
    headers: dict[str, str],
    parsed_body: dict[str, Any] | str,
) -> tuple[int, bytes, int | None] | None:
    with state.lock:
        state.requests.append(
            RecordedControlRequest(method=method, path=path, headers=headers, body=parsed_body)
        )
        now = time.monotonic()
        while state.timestamps and (now - state.timestamps[0]) >= state.window_secs:
            state.timestamps.popleft()
        if len(state.timestamps) >= state.rate_limit_per_window:
            return 429, _JSON_RATE_LIMITED, int(state.retry_after_secs)
        state.timestamps.append(now)
        if state.forced_statuses:
            f_code, f_retry = state.forced_statuses.popleft()
            body = _JSON_RATE_LIMITED if f_code == 429 else _JSON_FORCED_FAULT
            return int(f_code), body, f_retry
    return None


def _upsert_batch_accounts(state: GatewayControlState, items: Any) -> None:
    if not isinstance(items, list):
        return
    for item in items:
        if isinstance(item, dict) and item.get("id"):
            aid = str(item["id"])
            merged = dict(state.accounts.get(aid, {}))
            merged.update(_normalize_account_record(item))
            state.accounts[aid] = merged


def _dispatch_authenticated_control_route(
    state: GatewayControlState,
    method: str,
    path: str,
    body_dict: dict[str, Any],
) -> tuple[int, bytes]:
    if path in ("/api/v1/dashboard/muse/accounts", "/custom/muse-ai/accounts"):
        if method == "GET":
            return 200, _JSON_EMPTY_ACCOUNTS
        if method == "POST":
            _upsert_batch_accounts(state, body_dict.get("accounts", []))
            return 200, _JSON_OK

    if method == "POST" and path == "/api/v1/dashboard/muse/accounts/update":
        aid = str(body_dict.get("id", ""))
        if not aid or aid not in state.accounts:
            return 404, _JSON_ACCOUNT_NOT_FOUND
        state.accounts[aid].update(_normalize_account_record(body_dict))
        return 200, _JSON_OK

    if method == "POST" and path == "/api/v1/dashboard/muse/accounts/toggle":
        aid = str(body_dict.get("id", ""))
        if aid in state.accounts:
            state.accounts[aid]["enabled"] = bool(body_dict.get("enabled", True))
        return 200, _JSON_OK

    if method == "POST" and path == "/api/v1/dashboard/muse/accounts/remove":
        aid = str(body_dict.get("id", ""))
        state.accounts.pop(aid, None)
        return 200, _JSON_OK

    if path == "/api/v1/dashboard/muse/config":
        if method == "GET":
            return 200, _JSON_EMPTY_CONFIG
        if method == "POST":
            for k in ("vm_id", "ws_url"):
                if k in body_dict:
                    state.config[k] = str(body_dict[k])
            return 200, _JSON_OK

    return 404, _JSON_NOT_FOUND


def _route_control_request(
    state: GatewayControlState,
    method: str,
    path: str,
    auth_header: str,
    parsed_body: dict[str, Any] | str,
) -> tuple[int, bytes]:
    if path == "/api/v1/auth/status":
        return 200, _JSON_AUTH_STATUS
    if path.startswith("/api/v1/auth/") or path == "/dashboard":
        return 401, _JSON_UI_LOCKED
    if path == "/health":
        return 200, _JSON_HEALTHY
    if not _verify_bearer_header(auth_header, state.bearer_fixture):
        return 401, _JSON_UNAUTHORIZED

    body_dict = parsed_body if isinstance(parsed_body, dict) else {}
    with state.lock:
        return _dispatch_authenticated_control_route(state, method, path, body_dict)


class LoopbackGatewayControlMock:
    """Thread-safe loopback HTTP mock of `toolcase-gateway` control plane & 60-RPM sliding-window limiter."""

    def __init__(
        self,
        expected_api_key: str = "gw-loopback-fixture-01",
        rate_limit_per_window: int = 60,
        window_secs: float = 60.0,
        retry_after_secs: int = 1,
    ) -> None:
        self.state = GatewayControlState(
            bearer_fixture=expected_api_key,
            rate_limit_per_window=rate_limit_per_window,
            window_secs=window_secs,
            retry_after_secs=retry_after_secs,
        )
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), self._build_handler())
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    @property
    def base_url(self) -> str:
        host, port = self._server.server_address[:2]
        return urlunsplit((_LOOPBACK_SCHEME, f"{host}:{port}", "", "", ""))

    def start(self) -> LoopbackGatewayControlMock:
        self._thread.start()
        return self

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=3.0)

    def __enter__(self) -> LoopbackGatewayControlMock:
        return self.start()

    def __exit__(self, *_exc: object) -> None:
        self.close()

    def queue_fault(
        self,
        status: int,
        retry_after_secs: int | None = None,
    ) -> None:
        retry_val = int(retry_after_secs) if retry_after_secs is not None else None
        with self.state.lock:
            self.state.forced_statuses.append((int(status), retry_val))

    def recorded_requests(self) -> list[RecordedControlRequest]:
        with self.state.lock:
            return list(self.state.requests)

    def accounts_snapshot(self) -> dict[str, dict[str, Any]]:
        with self.state.lock:
            return {k: dict(v) for k, v in self.state.accounts.items()}

    def config_snapshot(self) -> dict[str, str]:
        with self.state.lock:
            return dict(self.state.config)

    def _build_handler(self) -> type[BaseHTTPRequestHandler]:
        state = self.state

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, _fmt: str, *_args: object) -> None:
                """Silence BaseHTTPRequestHandler stderr logging during unit tests."""

            def _send_static_json(
                self,
                code: int,
                raw_json: bytes,
                retry_after: int | None = None,
            ) -> None:
                self.send_response(int(code))
                self.send_header("Content-Type", "application/json")
                self.send_header("X-Content-Type-Options", "nosniff")
                self.send_header("Content-Length", str(len(raw_json)))
                if retry_after is not None:
                    self.send_header("Retry-After", str(int(retry_after)))
                self.end_headers()
                self.wfile.write(raw_json)

            def _handle(self, method: str) -> None:
                length = int(self.headers.get("Content-Length", "0") or "0")
                raw_bytes = self.rfile.read(length) if length > 0 else b""
                parsed_body = _decode_request_payload(raw_bytes)
                hdrs = {k.lower(): v for k, v in self.headers.items()}

                gated = _record_and_evaluate_gates(state, method, self.path, hdrs, parsed_body)
                if gated is not None:
                    g_code, g_raw, g_retry = gated
                    self._send_static_json(g_code, g_raw, g_retry)
                    return

                code, resp_raw = _route_control_request(
                    state,
                    method,
                    self.path,
                    self.headers.get("Authorization", ""),
                    parsed_body,
                )
                self._send_static_json(code, resp_raw)

            def do_GET(self) -> None:  # noqa: N802
                self._handle("GET")

            def do_POST(self) -> None:  # noqa: N802
                self._handle("POST")

        return Handler


def mint_mock_endorsement_v1_token(
    vm_id: str,
    timeout_epoch: int,
    extra_restrictions: tuple[str, ...] = ("uri-handle-prefix:/v1/noise",),
    delegation: dict[str, Any] | None = None,
) -> str:
    """Mints a synthetic `endorsement.v1.<url_safe_base64>.sig1.meta.sig2` envelope for validation tests."""
    claims: dict[str, Any] = {
        "restrictions": [
            f"timeout:{timeout_epoch}",
            f"hostname:{vm_id}.metaaivm.com",
            *extra_restrictions,
        ],
        "identity": "1540801075778925",
    }
    if delegation is not None:
        claims["delegation"] = delegation
    encoded = base64.urlsafe_b64encode(json.dumps(claims).encode("utf-8")).decode("ascii").rstrip("=")
    return f"endorsement.v1.{encoded}.sig1.eyJ1cmkiOiIvdjEvbm9pc2UifQ.sig2"


class MockStudioWorkspace:
    """Isolated temporary filesystem + SQLite WAL proxy DB + `.gw_state` in-flight job fixture."""

    def __init__(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="gw_mock_ws_")
        self.root = Path(self._tmp.name)
        self.env_path = self.root / ".env"
        self.config_path = self.root / "gateway.json"
        self.gw_root_state = self.root / ".gw_state"
        self.state_dir = self.gw_root_state / "museai"
        self.video_jobs_dir = self.state_dir / "video_jobs"
        self.image_jobs_dir = self.state_dir / "image_jobs"
        self.proxy_db_path = self.gw_root_state / "modules" / "proxy-guard" / "proxies.db"

        self.video_jobs_dir.mkdir(parents=True, exist_ok=True)
        self.image_jobs_dir.mkdir(parents=True, exist_ok=True)
        self.proxy_db_path.parent.mkdir(parents=True, exist_ok=True)

        self._write_0600(self.env_path, "GW_LISTEN_PORT=28130\n")
        self._write_0600(self.config_path, "{}\n")
        self._init_proxy_db()

    def _write_0600(self, target: Path, text: str) -> None:
        fd = os.open(str(target), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            os.write(fd, text.encode("utf-8"))
            os.fsync(fd)
        finally:
            os.close(fd)

    def _init_proxy_db(self) -> None:
        conn = sqlite3.connect(str(self.proxy_db_path))
        try:
            conn.execute("PRAGMA journal_mode=WAL;")
            conn.execute("BEGIN IMMEDIATE;")
            conn.execute(
                """
                CREATE TABLE proxies (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    country TEXT NOT NULL,
                    healthy INTEGER NOT NULL,
                    latency_ms INTEGER NOT NULL
                ) STRICT;
                """
            )
            conn.commit()
        finally:
            conn.close()
        os.chmod(self.proxy_db_path, 0o600)

    def seed_proxy(
        self,
        proxy_id: str,
        url: str,
        country: str = "US",
        healthy: bool = True,
        latency_ms: int = 45,
    ) -> None:
        conn = sqlite3.connect(str(self.proxy_db_path))
        try:
            conn.execute("BEGIN IMMEDIATE;")
            conn.execute(
                "INSERT OR REPLACE INTO proxies (id, url, country, healthy, latency_ms) VALUES (?, ?, ?, ?, ?);",
                (proxy_id, url, country, 1 if healthy else 0, latency_ms),
            )
            conn.commit()
        finally:
            conn.close()

    def seed_media_job(
        self,
        job_id: str,
        status: str = "processing",
        age_secs: int = 20,
        kind: str = "video",
    ) -> Path:
        if not _SAFE_JOB_ID_RE.fullmatch(job_id):
            raise ValueError(f"unsafe job_id: {job_id!r}")
        now = int(time.time())
        ts = max(1, now - age_secs)
        folder = self.video_jobs_dir if kind == "video" else self.image_jobs_dir
        path = folder / f"{job_id}.json"
        payload = {
            "job_id": job_id,
            "status": status,
            "created_at": ts,
            "updated_at": ts,
            "last_activity_at": ts,
        }
        self._write_0600(path, json.dumps(payload))
        os.utime(path, (ts, ts))
        return path

    def close(self) -> None:
        self._tmp.cleanup()

    def __enter__(self) -> MockStudioWorkspace:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()


def sanitize_stdio_inbound_headers(headers: dict[str, str]) -> dict[str, str]:
    """Mirrors `prepare_stdio_request_headers` in `src/modules/personal/sendfile.rs`."""
    cleaned = {
        k: v
        for k, v in headers.items()
        if not k.lower().startswith("x-gateway-sendfile")
    }
    cleaned["X-Gateway-Sendfile-Capable"] = "1"
    return cleaned


def _prepare_ndjson_input_lines(frames: list[dict[str, Any] | str]) -> str:
    lines_in: list[str] = []
    for frame in frames:
        if isinstance(frame, str):
            lines_in.append(frame)
            continue
        copy_frame = dict(frame)
        raw_hdrs = copy_frame.get("headers")
        if isinstance(raw_hdrs, dict):
            copy_frame["headers"] = sanitize_stdio_inbound_headers(
                {str(k): str(v) for k, v in raw_hdrs.items()}
            )
        else:
            copy_frame["headers"] = {"X-Gateway-Sendfile-Capable": "1"}
        lines_in.append(json.dumps(copy_frame))
    return "\n".join(lines_in) + "\n"


def run_stdio_stream_batch(
    command: list[str],
    frames: list[dict[str, Any] | str],
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    timeout_secs: float = 10.0,
) -> tuple[int, list[dict[str, Any]], str]:
    """Drives a `stdio-stream` process over NDJSON stdin/stdout with sanitized inbound headers."""
    proc = subprocess.run(
        command,
        cwd=str(cwd) if cwd else None,
        env=env,
        input=_prepare_ndjson_input_lines(frames),
        text=True,
        capture_output=True,
        timeout=timeout_secs,
        check=False,
    )
    parsed = [
        obj
        for raw_line in proc.stdout.splitlines()
        if raw_line.strip()
        for obj in (json.loads(raw_line),)
        if isinstance(obj, dict)
    ]
    return proc.returncode, parsed, proc.stderr
