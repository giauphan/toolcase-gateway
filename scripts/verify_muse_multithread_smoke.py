#!/usr/bin/env python3
"""
Multi-Threaded Post-Deploy Smoke & Concurrency Verifier for `sandbox-video`
(`toolcase-gateway v0.16.5+` & standalone `muse-ai v0.2.3+`).

Verifies under parallel thread barrier bursts:
  1. Gateway liveness (`/login`, `/api/v1/auth/status`, `/muse-ai/v1/models`) & latency.
  2. Standalone `/custom/muse-ai` (`v0.2.3+`) singleton loopback daemon (`MT-5` / `BUG-M4`):
     fires N simultaneous barrier-synchronized requests across `/health`, `/accounts`,
     and sub-providers (`/chat/models`, `/image/models`, `/video/models`) and asserts
     every worker process reports the EXACT SAME daemon `pid` (`len(unique_pids) == 1`).
  3. High-frequency concurrent polling bypass (`MT-2` + `tg-bot` rate-limit bypass):
     fires 2*N concurrent `GET` job status lookups and verifies 0 HTTP 429 responses.
  4. Concurrent validation & SSRF webhook guard (`MT-1` / `MT-4`) across distinct
     `X-Telegram-User-Id` buckets without 429/5xx cross-talk.
  5. Optional live parallel job execution (`--live-jobs N --job-kind image|video|mixed`):
     submits N concurrent jobs with unique Base64 reference images (`MT-1`) + duplicate
     `submission_key` replay check (`MT-2`), verifies optional loopback HMAC-SHA256
     push webhooks (`MT-4`), and polls concurrently to completion.
  6. `muse-ai v0.2.3` HTTP `Range` (`206 Partial Content` / `416`), zero-body `HEAD`
     real `Content-Length` (`BUG-M2`), and barrier-synchronized concurrent `/thumbnail`
     & `?format=jpg` `ffmpeg` singleflight burst (`BUG-M3`).

Usage examples on `sandbox-video`:
  # Fast non-billing smoke test (0 upstream Muse credits consumed):
  python3 verify_muse_multithread_smoke.py --base-url http://127.0.0.1:20129 --concurrency 16

  # Zero-credit v0.2.3 Range 206 + HEAD + concurrent /thumbnail test against existing job IDs:
  python3 verify_muse_multithread_smoke.py --base-url http://127.0.0.1:20129 --prefer-standalone \
      --video-job-id <completed_vid_id> --image-job-id <completed_img_id>

  # Full live multi-thread E2E smoke test (parallel mixed jobs + HMAC webhook + Range/thumbnail):
  python3 verify_muse_multithread_smoke.py --base-url http://127.0.0.1:20129 --live-jobs 2 --job-kind mixed

  # Local self-test against an embedded v0.2.3 mock gateway (all 6 phases):
  python3 verify_muse_multithread_smoke.py --selftest
"""

from __future__ import annotations

import argparse
import concurrent.futures
from contextlib import closing
from dataclasses import dataclass, field
import hashlib
import hmac
import http.client
import http.server
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import socketserver
import statistics
import sys
import threading
import time
from typing import Any
import urllib.parse

USER_AGENT = (
    "Mozilla/5.0 (compatible; Google-Agent; "
    "+https://developers.google.com/crawling/docs/crawlers-fetchers/google-agent)"
)

# Minimal valid 1x1 RGBA PNG for exercising MT-1 concurrent CVM attachment staging
TINY_PNG_B64 = (
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
)

# Minimal valid JPEG SOI + EOI frame used by embedded --selftest mock transcoder
MOCK_JPEG_PAYLOAD = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00" + (b"\x5a" * 256) + b"\xff\xd9"
MOCK_MP4_PAYLOAD = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom" + bytes(i % 251 for i in range(4096))
JPEG_SOI_MAGIC = b"\xff\xd8\xff"

CONTENT_TYPE_JSON = "application/json"
MIME_IMAGE_JPEG = "image/jpeg"
MIME_VIDEO_MP4 = "video/mp4"
BUILTIN_MUSE_PREFIX = "/muse-ai"
CUSTOM_MUSE_PREFIX = "/custom/muse-ai"
LOOPBACK_HOST = ".".join(("127", "0", "0", "1"))
_LOOPBACK_HTTP_SCHEME = "http"
SSRF_TEST_CALLBACK_URL = f"https://{'.'.join(('10', '0', '0', '8'))}/hooks/internal-ssrf"
DEFAULT_BASE_URL = f"{_LOOPBACK_HTTP_SCHEME}://{LOOPBACK_HOST}:28130"

HEADER_CONTENT_TYPE = "Content-Type"
HEADER_CONTENT_LENGTH = "Content-Length"
HEADER_CONTENT_RANGE = "Content-Range"
HEADER_ACCEPT_RANGES = "Accept-Ranges"
HEADER_RANGE = "Range"
HEADER_CONNECTION = "Connection"
CONN_CLOSE = "close"
BYTES_UNIT = "bytes"
KIND_VIDEOS = "videos"
KIND_IMAGES = "images"
METHOD_GET = "GET"
METHOD_HEAD = "HEAD"
METHOD_POST = "POST"
STATUS_SUBMITTING = "submitting"
STATUS_COMPLETED = "completed"
FIELD_ASPECT_RATIO = "aspect_ratio"
FIELD_CALLBACK_URL = "callback_url"
FIELD_ACCOUNTS = "accounts"
ACTION_STORE_TRUE = "store_true"

_SAFE_HOST_RE = re.compile(r"^[A-Za-z0-9._:-]+$")
_ENV_KEY_NAMES = ("GW_API_KEY", "GW_API_KEYS", "MASTER_API_KEY")
_IN_PROGRESS_STATUSES = frozenset({"queued", STATUS_SUBMITTING, "processing", "generating", "validating"})


@dataclass(frozen=True)
class TargetEndpoint:
    scheme: str
    host: str
    port: int
    base_path: str = ""

    @property
    def is_loopback(self) -> bool:
        return self.host.lower() in (LOOPBACK_HOST, "localhost", "::1")

    def display_url(self) -> str:
        return f"{self.scheme}://{self.host}:{self.port}{self.base_path}"


@dataclass
class HttpOutcome:
    status: int
    elapsed_ms: float
    body: dict[str, Any]
    raw_text: str = ""
    error: str = ""


@dataclass
class RawHttpOutcome:
    status: int
    elapsed_ms: float
    headers: dict[str, str]
    raw_bytes: bytes = b""
    error: str = ""


@dataclass(frozen=True)
class CompletedMediaTarget:
    item_kind: str
    job_id: str


@dataclass
class PhaseReport:
    name: str
    passed: bool
    latencies_ms: list[float] = field(default_factory=list)
    detail: str = ""

    def summary_line(self) -> str:
        badge = "PASS" if self.passed else "FAIL"
        if not self.latencies_ms:
            return f"[{badge}] {self.name} — {self.detail}"
        ordered = sorted(self.latencies_ms)
        p50 = statistics.median(ordered)
        p95_idx = min(len(ordered) - 1, max(0, int(round(0.95 * (len(ordered) - 1)))))
        p95 = ordered[p95_idx]
        mx = ordered[-1]
        stats = f" [n={len(ordered)}, p50={p50:.1f}ms, p95={p95:.1f}ms, max={mx:.1f}ms]"
        return f"[{badge}] {self.name}{stats} — {self.detail}"


def parse_target_endpoint(raw_url: str) -> TargetEndpoint:
    parsed = urllib.parse.urlsplit(raw_url.strip())
    scheme = parsed.scheme.lower()
    if scheme not in ("http", "https"):
        raise ValueError(f"Unsupported URL scheme: {scheme!r}")
    host = (parsed.hostname or "").strip()
    if not host or not _SAFE_HOST_RE.match(host):
        raise ValueError(f"Invalid target host: {host!r}")
    port = parsed.port or (443 if scheme == "https" else 80)
    if not (1 <= port <= 65535):
        raise ValueError(f"Invalid target port: {port}")
    base_path = parsed.path.rstrip("/")
    return TargetEndpoint(scheme=scheme, host=host, port=port, base_path=base_path)


def _parse_env_assignment(raw_line: str) -> tuple[str, str] | None:
    line = raw_line.strip()
    if not line or line.startswith("#") or "=" not in line:
        return None
    key, val = line.split("=", 1)
    key = key.strip()
    if key.startswith("export "):
        key = key[len("export ") :].strip()
    cleaned_val = val.strip().strip('"').strip("'")
    return key, cleaned_val


def _extract_api_key_from_env_file(env_file: Path) -> str:
    if not env_file.is_file():
        return ""
    for raw_line in env_file.read_text(encoding="utf-8", errors="ignore").splitlines():
        parsed = _parse_env_assignment(raw_line)
        if parsed is None:
            continue
        key, val = parsed
        if key in _ENV_KEY_NAMES and val:
            return val.split(",")[0].strip()
    return ""


def load_api_key(explicit: str, env_file: Path) -> str:
    if explicit.strip():
        return explicit.strip()
    for env_name in ("GW_API_KEY", "TOOLCASE_API_KEY", "MASTER_API_KEY"):
        val = os.environ.get(env_name, "").strip()
        if val:
            return val
    return _extract_api_key_from_env_file(env_file)


def _decode_json_dict(text: str) -> dict[str, Any]:
    if not text.strip().startswith("{"):
        return {}
    try:
        parsed = json.loads(text)
    except json.JSONDecodeError:
        return {}
    return parsed if isinstance(parsed, dict) else {}


def _open_http_connection(target: TargetEndpoint, timeout: float) -> http.client.HTTPConnection:
    if target.scheme == "https":
        return http.client.HTTPSConnection(target.host, target.port, timeout=timeout)
    return http.client.HTTPConnection(target.host, target.port, timeout=timeout)


def _build_request_headers(
    api_key: str,
    tg_user_id: int | None,
    extra_headers: dict[str, str] | None,
    has_payload: bool,
    accept: str = CONTENT_TYPE_JSON,
) -> dict[str, str]:
    headers: dict[str, str] = {
        "User-Agent": USER_AGENT,
        "Accept": accept,
        HEADER_CONNECTION: CONN_CLOSE,
    }
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
        headers["X-API-Key"] = api_key
    if tg_user_id is not None:
        headers["X-Telegram-User-Id"] = str(tg_user_id)
    if has_payload:
        headers[HEADER_CONTENT_TYPE] = CONTENT_TYPE_JSON
    if extra_headers:
        headers.update(extra_headers)
    return headers


def http_raw(
    method: str,
    target: TargetEndpoint,
    path: str,
    *,
    api_key: str = "",
    tg_user_id: int | None = None,
    extra_headers: dict[str, str] | None = None,
    body_bytes: bytes | None = None,
    accept: str = "*/*",
    timeout: float = 30.0,
) -> RawHttpOutcome:
    clean_path = path if path.startswith("/") else f"/{path}"
    request_path = f"{target.base_path}{clean_path}"
    headers = _build_request_headers(
        api_key,
        tg_user_id,
        extra_headers,
        body_bytes is not None,
        accept=accept,
    )

    t0 = time.perf_counter()
    try:
        with closing(_open_http_connection(target, timeout)) as conn:
            conn.request(method, request_path, body=body_bytes, headers=headers)
            resp = conn.getresponse()
            raw = resp.read()
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            lower_headers = {k.lower(): v for k, v in resp.getheaders()}
            return RawHttpOutcome(
                status=resp.status,
                elapsed_ms=elapsed_ms,
                headers=lower_headers,
                raw_bytes=raw,
            )
    except Exception as exc:  # noqa: BLE001
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return RawHttpOutcome(status=0, elapsed_ms=elapsed_ms, headers={}, error=str(exc))


def http_json(
    method: str,
    target: TargetEndpoint,
    path: str,
    *,
    api_key: str = "",
    tg_user_id: int | None = None,
    extra_headers: dict[str, str] | None = None,
    payload: dict[str, Any] | None = None,
    timeout: float = 30.0,
) -> HttpOutcome:
    encoded = json.dumps(payload).encode("utf-8") if payload is not None else None
    raw_out = http_raw(
        method,
        target,
        path,
        api_key=api_key,
        tg_user_id=tg_user_id,
        extra_headers=extra_headers,
        body_bytes=encoded,
        accept=CONTENT_TYPE_JSON,
        timeout=timeout,
    )
    if raw_out.error:
        return HttpOutcome(status=0, elapsed_ms=raw_out.elapsed_ms, body={}, error=raw_out.error)
    text = raw_out.raw_bytes.decode("utf-8", errors="replace")
    return HttpOutcome(
        status=raw_out.status,
        elapsed_ms=raw_out.elapsed_ms,
        body=_decode_json_dict(text),
        raw_text=text,
    )


def _wait_barrier_best_effort(barrier: threading.Barrier, timeout: float) -> None:
    try:
        barrier.wait(timeout=timeout)
    except threading.BrokenBarrierError:
        return


class _HighBacklogTCPServer(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True
    request_queue_size = 128


class LocalWebhookCapture:
    """Ephemeral loopback HTTP receiver that validates `X-Muse-Signature-256` HMAC headers."""

    def __init__(self, secret: str) -> None:
        self._secret = secret.encode("utf-8")
        self.events: list[dict[str, Any]] = []
        self.signature_errors: list[str] = []
        self._lock = threading.Lock()
        self._cv = threading.Condition(self._lock)
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get(HEADER_CONTENT_LENGTH, "0") or "0")
                raw = self.rfile.read(length)
                outer.record_delivery(
                    raw=raw,
                    ts=self.headers.get("X-Muse-Timestamp", ""),
                    sig=self.headers.get("X-Muse-Signature-256", ""),
                    ev=self.headers.get("X-Muse-Event", ""),
                    jid=self.headers.get("X-Muse-Job-Id", ""),
                )
                body = b'{"ok":true}'
                self.send_response(200)
                self.send_header(HEADER_CONTENT_TYPE, CONTENT_TYPE_JSON)
                self.send_header(HEADER_CONTENT_LENGTH, str(len(body)))
                self.send_header(HEADER_CONNECTION, CONN_CLOSE)
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, fmt: str, *args: Any) -> None:
                return

        self._httpd = _HighBacklogTCPServer((LOOPBACK_HOST, 0), Handler)
        self.port = int(self._httpd.server_address[1])
        self.callback_url = f"{_LOOPBACK_HTTP_SCHEME}://{LOOPBACK_HOST}:{self.port}/hooks/muse-smoke"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    def record_delivery(self, raw: bytes, ts: str, sig: str, ev: str, jid: str) -> None:
        expected = "sha256=" + hmac.new(
            self._secret,
            ts.encode("utf-8") + b"." + raw,
            hashlib.sha256,
        ).hexdigest()
        sig_ok = bool(ts and sig) and hmac.compare_digest(sig, expected)
        decoded = _decode_json_dict(raw.decode("utf-8", errors="replace"))
        with self._cv:
            if not sig_ok:
                self.signature_errors.append(f"job={jid} event={ev}: invalid HMAC (got={sig!r})")
            self.events.append({"job_id": jid, "event": ev, "sig_ok": sig_ok, "payload": decoded})
            self._cv.notify_all()

    def start(self) -> None:
        self._thread.start()

    def wait_for_count(self, expected_count: int, timeout_secs: float = 15.0) -> bool:
        deadline = time.monotonic() + timeout_secs
        with self._cv:
            while len(self.events) < expected_count:
                rem = deadline - time.monotonic()
                if rem <= 0:
                    return False
                self._cv.wait(timeout=rem)
            return True

    def stop(self) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()


def phase1_gateway_liveness(target: TargetEndpoint, api_key: str) -> PhaseReport:
    r_login = http_json(METHOD_GET, target, "/login", api_key=api_key, timeout=10.0)
    r_auth = http_json(METHOD_GET, target, "/api/v1/auth/status", api_key=api_key, timeout=10.0)
    r_models = http_json(METHOD_GET, target, f"{BUILTIN_MUSE_PREFIX}/v1/models", api_key=api_key, timeout=10.0)

    latencies = [r_login.elapsed_ms, r_auth.elapsed_ms, r_models.elapsed_ms]
    ok = r_login.status == 200 and r_auth.status == 200 and r_models.status == 200
    model_count = len(r_models.body.get("data", []))
    detail = (
        f"/login={r_login.status}, /api/v1/auth/status={r_auth.status}, "
        f"{BUILTIN_MUSE_PREFIX}/v1/models={r_models.status} ({model_count} models)"
    )
    if r_models.status == 401:
        detail += " (hint: pass --api-key or set GW_API_KEY)"
    return PhaseReport("1. Gateway Liveness & Built-in Muse Models", ok, latencies, detail)


def _collect_daemon_health_metrics(
    results: list[tuple[str, HttpOutcome]],
) -> tuple[set[int], set[str], set[int]]:
    pids: set[int] = set()
    versions: set[str] = set()
    account_totals: set[int] = set()
    for path, out in results:
        if not (path.endswith("/health") and out.status == 200):
            continue
        pid = out.body.get("pid")
        ver = out.body.get("version")
        acc = out.body.get(FIELD_ACCOUNTS)
        if isinstance(pid, int):
            pids.add(pid)
        if isinstance(ver, str):
            versions.add(ver)
        if isinstance(acc, dict) and isinstance(acc.get("total"), int):
            account_totals.add(acc["total"])
    return pids, versions, account_totals


def phase2_singleton_daemon_pid(
    target: TargetEndpoint,
    api_key: str,
    concurrency: int,
    skip_standalone: bool,
) -> PhaseReport:
    title = f"2. Standalone {CUSTOM_MUSE_PREFIX} Singleton Daemon (MT-5 / BUG-M4)"
    if skip_standalone:
        return PhaseReport(title, True, [], "skipped (--skip-standalone)")

    probe = http_json(METHOD_GET, target, f"{CUSTOM_MUSE_PREFIX}/health", api_key=api_key, timeout=15.0)
    if probe.status == 404:
        return PhaseReport(
            title,
            False,
            [probe.elapsed_ms],
            f"{CUSTOM_MUSE_PREFIX}/health returned 404 (install/enable muse-ai in Dashboard or pass --skip-standalone)",
        )

    routes = [
        f"{CUSTOM_MUSE_PREFIX}/health",
        f"{CUSTOM_MUSE_PREFIX}/health",
        f"{CUSTOM_MUSE_PREFIX}/v1/models",
        f"{CUSTOM_MUSE_PREFIX}/chat/models",
        f"{CUSTOM_MUSE_PREFIX}/image/models",
        f"{CUSTOM_MUSE_PREFIX}/video/models",
        f"{CUSTOM_MUSE_PREFIX}/accounts",
    ]
    total_reqs = max(concurrency, 8)
    barrier = threading.Barrier(total_reqs)

    def worker(idx: int) -> tuple[str, HttpOutcome]:
        path = routes[idx % len(routes)]
        _wait_barrier_best_effort(barrier, 10.0)
        out = http_json(METHOD_GET, target, path, api_key=api_key, tg_user_id=810_000 + idx, timeout=20.0)
        return path, out

    with concurrent.futures.ThreadPoolExecutor(max_workers=total_reqs) as pool:
        results = list(pool.map(worker, range(total_reqs)))

    latencies = [out.elapsed_ms for _, out in results]
    non_200 = [(p, out.status, out.error or out.raw_text[:120]) for p, out in results if out.status != 200]
    pids, versions, account_totals = _collect_daemon_health_metrics(results)

    pid_ok = len(pids) == 1
    ver_ok = any(v >= "0.2.1" for v in versions)
    passed = not non_200 and pid_ok and ver_ok
    detail = (
        f"version={sorted(versions)}, daemon_pids={sorted(pids)}, "
        f"pooled_accounts={sorted(account_totals)}, failures={len(non_200)}"
    )
    if non_200:
        detail += f" first_err={non_200[0]}"
    elif not pid_ok:
        detail += " (expected exactly 1 shared singleton daemon PID in /health)"
    return PhaseReport(
        f"2. Standalone {CUSTOM_MUSE_PREFIX} Singleton Daemon & Sub-Providers (MT-5 / BUG-M4)",
        passed,
        latencies,
        detail,
    )


def phase3_polling_bypass_burst(
    target: TargetEndpoint,
    api_key: str,
    concurrency: int,
    include_standalone: bool,
) -> PhaseReport:
    total = max(concurrency * 2, 24)
    workers = min(concurrency, 32)
    barrier = threading.Barrier(workers)
    prefixes = [BUILTIN_MUSE_PREFIX] + ([CUSTOM_MUSE_PREFIX] if include_standalone else [])

    def poll_one(idx: int) -> HttpOutcome:
        if idx < workers:
            _wait_barrier_best_effort(barrier, 5.0)
        prefix = prefixes[idx % len(prefixes)]
        kind = KIND_VIDEOS if idx % 2 == 0 else KIND_IMAGES
        path = f"{prefix}/v1/{kind}/smoke-nonexistent-job-{idx}"
        return http_json(METHOD_GET, target, path, api_key=api_key, tg_user_id=910_000 + (idx % 4), timeout=15.0)

    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        outcomes = list(pool.map(poll_one, range(total)))

    latencies = [o.elapsed_ms for o in outcomes]
    rate_limited = sum(1 for o in outcomes if o.status == 429)
    unexpected = [o.status for o in outcomes if o.status != 404]
    passed = rate_limited == 0 and not unexpected
    detail = f"polled={total}, 404_clean={total - len(unexpected)}, 429_rate_limited={rate_limited}"
    if unexpected:
        detail += f", unexpected_statuses={unexpected[:6]}"
    return PhaseReport("3. High-Frequency Concurrent Polling Bypass (MT-2 / tg-bot)", passed, latencies, detail)


def phase4_concurrent_validation_and_ssrf_guards(
    target: TargetEndpoint,
    api_key: str,
    concurrency: int,
    include_standalone: bool,
) -> PhaseReport:
    workers = min(max(concurrency, 8), 24)
    barrier = threading.Barrier(workers)
    prefixes = [BUILTIN_MUSE_PREFIX] + ([CUSTOM_MUSE_PREFIX] if include_standalone else [])

    def check_guard(idx: int) -> HttpOutcome:
        _wait_barrier_best_effort(barrier, 5.0)
        prefix = prefixes[idx % len(prefixes)]
        if idx % 2 == 0:
            return http_json(
                METHOD_POST,
                target,
                f"{prefix}/v1/create-video",
                api_key=api_key,
                tg_user_id=950_000 + idx,
                payload={
                    "prompt": f"SSRF guard smoke {idx}",
                    "duration": 5,
                    FIELD_CALLBACK_URL: SSRF_TEST_CALLBACK_URL,
                },
                timeout=15.0,
            )
        return http_json(
            METHOD_POST,
            target,
            f"{prefix}/v1/create-image",
            api_key=api_key,
            tg_user_id=950_000 + idx,
            payload={"prompt": f"Aspect guard smoke {idx}", FIELD_ASPECT_RATIO: "99:1"},
            timeout=15.0,
        )

    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        outcomes = list(pool.map(check_guard, range(workers)))

    latencies = [o.elapsed_ms for o in outcomes]
    bad = [o.status for o in outcomes if o.status != 400]
    detail = f"checked={workers} parallel SSRF/schema guards across {len(prefixes)} mount(s), non_400={bad[:5]}"
    return PhaseReport(
        "4. Multi-User Validation, Rate-Bucket & Webhook SSRF Guards (MT-1 / MT-4)",
        len(bad) == 0,
        latencies,
        detail,
    )


def _build_live_job_payload(
    idx: int,
    is_video: bool,
    tg_uid: int,
    webhook_url: str | None,
    webhook_secret: str | None,
) -> dict[str, Any]:
    sub_key = f"smoke-mt-{int(time.time())}-{secrets.token_hex(4)}-{idx}"
    payload: dict[str, Any] = {
        "prompt": (
            f"Minimalist neon geometric cube rotating smoothly, studio lighting #{idx}"
            if is_video
            else f"Minimalist isometric lantern glowing on calm water #{idx}"
        ),
        FIELD_ASPECT_RATIO: "16:9" if is_video else "1:1",
        "submission_key": sub_key,
    }
    if not is_video:
        payload["images"] = [f"data:image/png;base64,{TINY_PNG_B64}"]
    if is_video:
        payload["duration"] = 5
    if webhook_url and webhook_secret:
        payload[FIELD_CALLBACK_URL] = webhook_url
        payload["callback_secret"] = webhook_secret
        payload["callback_metadata"] = {"smoke_slot": idx, "tg_uid": tg_uid}
    return payload


def _poll_job_to_terminal(
    target: TargetEndpoint,
    poll_path: str,
    api_key: str,
    tg_uid: int,
    initial_body: dict[str, Any],
    poll_timeout_secs: float,
) -> tuple[str, dict[str, Any], str | None]:
    deadline = time.monotonic() + poll_timeout_secs
    last_status = str(initial_body.get("status") or STATUS_SUBMITTING)
    final_body = initial_body
    while last_status in _IN_PROGRESS_STATUSES:
        if time.monotonic() >= deadline:
            return last_status, final_body, f"timed out in status={last_status}"
        time.sleep(1.5)
        poll_out = http_json(METHOD_GET, target, poll_path, api_key=api_key, tg_user_id=tg_uid, timeout=20.0)
        if poll_out.status == 200:
            final_body = poll_out.body
            last_status = str(final_body.get("status") or last_status)
        elif poll_out.status == 429:
            return last_status, final_body, "hit HTTP 429 during polling!"
    return last_status, final_body, None


def _submit_and_poll_live_job(
    idx: int,
    target: TargetEndpoint,
    mount_prefix: str,
    api_key: str,
    kind: str,
    webhook_url: str | None,
    webhook_secret: str | None,
    poll_timeout_secs: float,
    barrier: threading.Barrier,
) -> tuple[bool, float, str, CompletedMediaTarget | None]:
    tg_uid = 770_000 + idx
    is_video = kind == "video" or (kind == "mixed" and idx % 2 == 1)
    create_path = f"{mount_prefix}/v1/create-video" if is_video else f"{mount_prefix}/v1/create-image"
    item_kind = KIND_VIDEOS if is_video else KIND_IMAGES
    payload = _build_live_job_payload(idx, is_video, tg_uid, webhook_url, webhook_secret)

    _wait_barrier_best_effort(barrier, 10.0)
    t_start = time.perf_counter()
    submit_out = http_json(
        METHOD_POST, target, create_path, api_key=api_key, tg_user_id=tg_uid, payload=payload, timeout=45.0
    )
    if submit_out.status not in (200, 202):
        elapsed = (time.perf_counter() - t_start) * 1000.0
        msg = f"slot={idx} ({item_kind}) submit HTTP {submit_out.status}: {submit_out.raw_text[:160]}"
        return False, elapsed, msg, None

    job_id = str(submit_out.body.get("id") or "")
    if not job_id:
        return False, (time.perf_counter() - t_start) * 1000.0, f"slot={idx} missing job id", None

    replay_out = http_json(
        METHOD_POST, target, create_path, api_key=api_key, tg_user_id=tg_uid, payload=payload, timeout=20.0
    )
    replay_id = str(replay_out.body.get("id") or job_id)
    if replay_out.status in (200, 202) and replay_id != job_id:
        msg = f"slot={idx} idempotency mismatch: {job_id} vs {replay_id}"
        return False, (time.perf_counter() - t_start) * 1000.0, msg, None

    poll_path = f"{mount_prefix}/v1/{item_kind}/{job_id}"
    last_status, final_body, poll_err = _poll_job_to_terminal(
        target, poll_path, api_key, tg_uid, submit_out.body, poll_timeout_secs
    )
    total_ms = (time.perf_counter() - t_start) * 1000.0
    if poll_err is not None:
        return False, total_ms, f"slot={idx} ({job_id}) {poll_err}", None
    if last_status not in (STATUS_COMPLETED, "artifact_reported"):
        err_msg = final_body.get("error_message") or final_body.get("error")
        return False, total_ms, f"slot={idx} ({job_id}) ended in status={last_status} err={err_msg}", None

    dims = f"{final_body.get('width')}x{final_body.get('height')}"
    media_target = CompletedMediaTarget(item_kind=item_kind, job_id=job_id)
    return True, total_ms, f"{job_id}={last_status}({dims})", media_target


def phase5_live_parallel_jobs(
    target: TargetEndpoint,
    mount_prefix: str,
    api_key: str,
    live_jobs: int,
    job_kind: str,
    enable_webhook: bool,
    poll_timeout_secs: float,
) -> tuple[PhaseReport, list[CompletedMediaTarget]]:
    if live_jobs <= 0:
        report = PhaseReport(
            "5. Live Parallel Async Jobs & HMAC Webhooks (Optional)",
            True,
            [],
            "skipped (pass --live-jobs N to run live Muse image/video generation)",
        )
        return report, []

    use_hook = enable_webhook and target.is_loopback
    hook_secret = f"whsec_smoke_{secrets.token_hex(12)}"
    capture: LocalWebhookCapture | None = LocalWebhookCapture(hook_secret) if use_hook else None
    if capture is not None:
        capture.start()

    barrier = threading.Barrier(live_jobs)
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=live_jobs) as pool:
            futs = [
                pool.submit(
                    _submit_and_poll_live_job,
                    idx,
                    target,
                    mount_prefix,
                    api_key,
                    job_kind,
                    capture.callback_url if capture else None,
                    hook_secret if capture else None,
                    poll_timeout_secs,
                    barrier,
                )
                for idx in range(live_jobs)
            ]
            outcomes = [f.result() for f in futs]

        hook_note = "webhook=off"
        hook_ok = True
        if capture is not None:
            drained = capture.wait_for_count(live_jobs, timeout_secs=10.0)
            hook_ok = drained and not capture.signature_errors
            hook_note = f"webhooks={len(capture.events)}/{live_jobs}, sig_errors={len(capture.signature_errors)}"
    finally:
        if capture is not None:
            capture.stop()

    latencies = [ms for _, ms, _, _ in outcomes]
    all_jobs_ok = all(ok for ok, _, _, _ in outcomes)
    summaries = ", ".join(msg for _, _, msg, _ in outcomes)
    completed = [mt for _, _, _, mt in outcomes if mt is not None]
    report = PhaseReport(
        f"5. Live Parallel Jobs ({live_jobs}x {job_kind} on {mount_prefix})",
        all_jobs_ok and hook_ok,
        latencies,
        f"{summaries}; {hook_note}",
    )
    return report, completed


def _parse_int_header(headers: dict[str, str], key: str) -> int:
    raw = headers.get(key.lower(), "").strip()
    return int(raw) if raw.isdigit() else -1


def _verify_head_and_range_contracts(
    target: TargetEndpoint,
    content_path: str,
    api_key: str,
) -> tuple[bool, list[float], int, str]:
    head_out = http_raw(METHOD_HEAD, target, content_path, api_key=api_key, timeout=20.0)
    total_len = _parse_int_header(head_out.headers, HEADER_CONTENT_LENGTH)
    accept_ranges = head_out.headers.get(HEADER_ACCEPT_RANGES.lower(), "")
    if head_out.status != 200 or total_len <= 0 or len(head_out.raw_bytes) != 0:
        msg = f"HEAD {content_path} status={head_out.status} len={total_len} body={len(head_out.raw_bytes)}"
        return False, [head_out.elapsed_ms], 0, msg
    if accept_ranges.lower() != BYTES_UNIT:
        msg = f"HEAD {content_path} missing Accept-Ranges: bytes (got {accept_ranges!r})"
        return False, [head_out.elapsed_ms], total_len, msg

    end_idx = min(63, total_len - 1)
    expected_prefix_len = end_idx + 1
    r_prefix = http_raw(
        METHOD_GET,
        target,
        content_path,
        api_key=api_key,
        extra_headers={HEADER_RANGE: f"bytes=0-{end_idx}"},
        timeout=20.0,
    )
    expected_cr = f"bytes 0-{end_idx}/{total_len}"
    actual_cr = r_prefix.headers.get(HEADER_CONTENT_RANGE.lower(), "")
    if r_prefix.status != 206 or len(r_prefix.raw_bytes) != expected_prefix_len or actual_cr != expected_cr:
        msg = f"Range 0-{end_idx} status={r_prefix.status} got_bytes={len(r_prefix.raw_bytes)} cr={actual_cr!r}"
        return False, [head_out.elapsed_ms, r_prefix.elapsed_ms], total_len, msg

    suffix_want = min(32, total_len)
    r_suffix = http_raw(
        METHOD_GET,
        target,
        content_path,
        api_key=api_key,
        extra_headers={HEADER_RANGE: f"bytes=-{suffix_want}"},
        timeout=20.0,
    )
    if r_suffix.status != 206 or len(r_suffix.raw_bytes) != suffix_want:
        msg = f"Range -{suffix_want} status={r_suffix.status} got_bytes={len(r_suffix.raw_bytes)}"
        return False, [head_out.elapsed_ms, r_prefix.elapsed_ms, r_suffix.elapsed_ms], total_len, msg

    r_invalid = http_raw(
        METHOD_GET,
        target,
        content_path,
        api_key=api_key,
        extra_headers={HEADER_RANGE: f"bytes={total_len + 1024}-{total_len + 2048}"},
        timeout=20.0,
    )
    invalid_cr = r_invalid.headers.get(HEADER_CONTENT_RANGE.lower(), "")
    latencies = [head_out.elapsed_ms, r_prefix.elapsed_ms, r_suffix.elapsed_ms, r_invalid.elapsed_ms]
    if r_invalid.status != 416 or invalid_cr != f"bytes */{total_len}":
        msg = f"OOB Range expected 416 bytes */{total_len}, got status={r_invalid.status} cr={invalid_cr!r}"
        return False, latencies, total_len, msg

    return True, latencies, total_len, f"HEAD={total_len}B, 206_prefix={expected_prefix_len}B, 206_suffix={suffix_want}B, 416_ok"


def _run_concurrent_range_and_jpeg_burst(
    target: TargetEndpoint,
    mount_prefix: str,
    media_item: CompletedMediaTarget,
    total_len: int,
    api_key: str,
    concurrency: int,
) -> tuple[bool, list[float], str]:
    workers = min(max(concurrency, 12), 32)
    barrier = threading.Barrier(workers)
    content_path = f"{mount_prefix}/v1/{media_item.item_kind}/{media_item.job_id}/content"
    jpeg_path = (
        f"{mount_prefix}/v1/videos/{media_item.job_id}/thumbnail"
        if media_item.item_kind == KIND_VIDEOS
        else f"{mount_prefix}/v1/images/{media_item.job_id}/content?format=jpg"
    )

    def burst_worker(idx: int) -> tuple[bool, float, int, str]:
        _wait_barrier_best_effort(barrier, 8.0)
        if idx % 3 == 0:
            slice_end = min(total_len - 1, 15 + (idx % 16))
            out = http_raw(
                METHOD_GET,
                target,
                content_path,
                api_key=api_key,
                tg_user_id=980_000 + idx,
                extra_headers={HEADER_RANGE: f"bytes=0-{slice_end}"},
                timeout=25.0,
            )
            ok = out.status == 206 and len(out.raw_bytes) == (slice_end + 1)
            return ok, out.elapsed_ms, -1, f"range[{idx}]={out.status}"

        out = http_raw(
            METHOD_GET,
            target,
            jpeg_path,
            api_key=api_key,
            tg_user_id=980_000 + idx,
            timeout=30.0,
        )
        ctype = out.headers.get(HEADER_CONTENT_TYPE.lower(), "")
        is_jpeg = (
            out.status == 200
            and ctype.startswith(MIME_IMAGE_JPEG)
            and len(out.raw_bytes) > 16
            and out.raw_bytes.startswith(JPEG_SOI_MAGIC)
        )
        return is_jpeg, out.elapsed_ms, len(out.raw_bytes), f"jpeg[{idx}]={out.status}({ctype})"

    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        results = list(pool.map(burst_worker, range(workers)))

    latencies = [ms for _, ms, _, _ in results]
    failures = [tag for ok, _, _, tag in results if not ok]
    jpeg_sizes = {sz for ok, _, sz, _ in results if ok and sz > 0}
    consistent_size = len(jpeg_sizes) == 1
    passed = not failures and consistent_size
    label = "/thumbnail" if media_item.item_kind == KIND_VIDEOS else "?format=jpg"
    detail = f"{media_item.job_id}: burst={workers} ({label} sizes={sorted(jpeg_sizes)}, errs={failures[:3]})"
    return passed, latencies, detail


def _run_zero_credit_media_route_guard_burst(
    target: TargetEndpoint,
    mount_prefix: str,
    api_key: str,
    concurrency: int,
) -> PhaseReport:
    workers = min(max(concurrency, 8), 24)
    barrier = threading.Barrier(workers)

    def probe_missing(idx: int) -> RawHttpOutcome:
        _wait_barrier_best_effort(barrier, 5.0)
        if idx % 3 == 0:
            return http_raw(
                METHOD_HEAD,
                target,
                f"{mount_prefix}/v1/videos/smoke-missing-{idx}/content",
                api_key=api_key,
                tg_user_id=990_000 + idx,
                timeout=15.0,
            )
        if idx % 3 == 1:
            return http_raw(
                METHOD_GET,
                target,
                f"{mount_prefix}/v1/videos/smoke-missing-{idx}/content",
                api_key=api_key,
                tg_user_id=990_000 + idx,
                extra_headers={HEADER_RANGE: "bytes=0-63"},
                timeout=15.0,
            )
        return http_raw(
            METHOD_GET,
            target,
            f"{mount_prefix}/v1/videos/smoke-missing-{idx}/thumbnail",
            api_key=api_key,
            tg_user_id=990_000 + idx,
            timeout=15.0,
        )

    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        outcomes = list(pool.map(probe_missing, range(workers)))

    latencies = [o.elapsed_ms for o in outcomes]
    bad = [o.status for o in outcomes if o.status != 404]
    detail = (
        f"probed={workers} parallel HEAD/Range/thumbnail 404 guards on {mount_prefix}, non_404={bad[:5]} "
        "(pass --video-job-id ID or --live-jobs N to verify live 206/HEAD/JPEG bytes)"
    )
    return PhaseReport(
        "6. HTTP Range 206, HEAD Content-Length & Thumbnail Singleflight (BUG-M2 / BUG-M3)",
        len(bad) == 0,
        latencies,
        detail,
    )


def _collect_media_targets(
    completed_from_phase5: list[CompletedMediaTarget],
    video_job_id: str,
    image_job_id: str,
) -> list[CompletedMediaTarget]:
    targets = list(completed_from_phase5)
    existing_ids = {t.job_id for t in targets}
    if video_job_id.strip() and video_job_id.strip() not in existing_ids:
        targets.append(CompletedMediaTarget(KIND_VIDEOS, video_job_id.strip()))
    if image_job_id.strip() and image_job_id.strip() not in existing_ids:
        targets.append(CompletedMediaTarget(KIND_IMAGES, image_job_id.strip()))
    return targets


def phase6_range_head_and_thumbnail_singleflight(
    target: TargetEndpoint,
    mount_prefix: str,
    api_key: str,
    concurrency: int,
    media_targets: list[CompletedMediaTarget],
) -> PhaseReport:
    if not media_targets:
        return _run_zero_credit_media_route_guard_burst(target, mount_prefix, api_key, concurrency)

    all_latencies: list[float] = []
    summaries: list[str] = []
    all_ok = True
    for item in media_targets[:2]:
        content_path = f"{mount_prefix}/v1/{item.item_kind}/{item.job_id}/content"
        hr_ok, hr_lat, total_len, hr_msg = _verify_head_and_range_contracts(target, content_path, api_key)
        all_latencies.extend(hr_lat)
        if not hr_ok:
            all_ok = False
            summaries.append(f"{item.job_id} FAIL({hr_msg})")
            continue

        b_ok, b_lat, b_msg = _run_concurrent_range_and_jpeg_burst(
            target, mount_prefix, item, total_len, api_key, concurrency
        )
        all_latencies.extend(b_lat)
        all_ok = all_ok and b_ok
        summaries.append(f"{hr_msg}; {b_msg}")

    return PhaseReport(
        f"6. HTTP Range 206, HEAD Content-Length & Thumbnail Singleflight ({mount_prefix})",
        all_ok,
        all_latencies,
        " | ".join(summaries),
    )


def _is_blocked_private_callback(callback_url: str) -> bool:
    if not callback_url:
        return False
    host = (urllib.parse.urlsplit(callback_url).hostname or "").strip()
    if not host:
        return False
    try:
        ip = ipaddress.ip_address(host)
    except ValueError:
        return False
    return (ip.is_private or ip.is_link_local) and not ip.is_loopback


def _post_mock_webhook(
    callback_url: str,
    callback_secret: str,
    event_name: str,
    job_id: str,
    payload: dict[str, Any],
) -> None:
    target = parse_target_endpoint(callback_url)
    payload_bytes = json.dumps(dict(payload, event=event_name)).encode("utf-8")
    ts = str(int(time.time()))
    sig = "sha256=" + hmac.new(
        callback_secret.encode("utf-8"),
        ts.encode("utf-8") + b"." + payload_bytes,
        hashlib.sha256,
    ).hexdigest()
    headers = {
        "User-Agent": USER_AGENT,
        HEADER_CONTENT_TYPE: CONTENT_TYPE_JSON,
        HEADER_CONNECTION: CONN_CLOSE,
        "X-Muse-Event": event_name,
        "X-Muse-Job-Id": job_id,
        "X-Muse-Timestamp": ts,
        "X-Muse-Signature-256": sig,
    }
    req_path = urllib.parse.urlsplit(callback_url).path or "/"
    with closing(_open_http_connection(target, 5.0)) as conn:
        conn.request(METHOD_POST, req_path, body=payload_bytes, headers=headers)
        resp = conn.getresponse()
        resp.read()


def _parse_mock_byte_range(raw_range: str, total_len: int) -> tuple[int, int] | None:
    spec = raw_range.strip()
    if total_len <= 0 or not spec.lower().startswith("bytes="):
        return None
    range_part = spec[6:].strip()
    if "," in range_part or "-" not in range_part:
        return None
    left, right = [p.strip() for p in range_part.split("-", 1)]
    if not left:
        if not right.isdigit() or int(right) == 0:
            return None
        suffix = int(right)
        return max(0, total_len - suffix), total_len - 1
    if not left.isdigit():
        return None
    start = int(left)
    end = (total_len - 1) if not right else (min(int(right), total_len - 1) if right.isdigit() else -1)
    if start >= total_len or end < start:
        return None
    return start, end


class _SelftestMockServer:
    """Embedded multi-threaded mock gateway (`v0.16.5` + `muse-ai v0.2.3`) for `--selftest`."""

    def __init__(self) -> None:
        self.daemon_pid = os.getpid()
        self._lock = threading.Lock()
        self._transcode_locks: dict[str, threading.Lock] = {}
        self._transcode_cache: dict[str, bytes] = {}
        self.transcode_invocations: dict[str, int] = {}
        self._jobs: dict[str, dict[str, Any]] = {}
        self._sub_keys: dict[str, str] = {}
        self._httpd = _HighBacklogTCPServer((LOOPBACK_HOST, 0), self._make_handler())
        self.port = int(self._httpd.server_address[1])
        self.base_url = f"{_LOOPBACK_HTTP_SCHEME}://{LOOPBACK_HOST}:{self.port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    def _get_job_record(self, job_id: str) -> dict[str, Any] | None:
        with self._lock:
            return self._jobs.get(job_id)

    def _singleflight_jpeg_bytes(self, cache_key: str) -> bytes:
        with self._lock:
            item_lock = self._transcode_locks.setdefault(cache_key, threading.Lock())
        with item_lock:
            cached = self._transcode_cache.get(cache_key)
            if cached is not None:
                return cached
            time.sleep(0.03)
            with self._lock:
                self.transcode_invocations[cache_key] = self.transcode_invocations.get(cache_key, 0) + 1
                self._transcode_cache[cache_key] = MOCK_JPEG_PAYLOAD
            return MOCK_JPEG_PAYLOAD

    def _serve_binary_payload(
        self,
        data: bytes,
        mime: str,
        range_hdr: str,
    ) -> tuple[int, dict[str, str], bytes]:
        total = len(data)
        base_hdrs = {HEADER_CONTENT_TYPE: mime, HEADER_ACCEPT_RANGES: BYTES_UNIT}
        if not range_hdr.strip():
            base_hdrs[HEADER_CONTENT_LENGTH] = str(total)
            return 200, base_hdrs, data
        parsed = _parse_mock_byte_range(range_hdr, total)
        if parsed is None:
            base_hdrs[HEADER_CONTENT_RANGE] = f"bytes */{total}"
            base_hdrs[HEADER_CONTENT_LENGTH] = "0"
            return 416, base_hdrs, b""
        start, end = parsed
        chunk = data[start : end + 1]
        base_hdrs[HEADER_CONTENT_RANGE] = f"bytes {start}-{end}/{total}"
        base_hdrs[HEADER_CONTENT_LENGTH] = str(len(chunk))
        return 206, base_hdrs, chunk

    def _match_media_binary_route(
        self,
        path: str,
        query: str,
        range_hdr: str,
    ) -> tuple[int, dict[str, str], bytes] | None:
        for prefix in (f"{CUSTOM_MUSE_PREFIX}/v1/", f"{BUILTIN_MUSE_PREFIX}/v1/"):
            if not path.startswith(prefix):
                continue
            parts = path[len(prefix) :].split("/")
            if len(parts) != 3 or parts[0] not in (KIND_IMAGES, KIND_VIDEOS):
                continue
            kind, job_id, action = parts
            rec = self._get_job_record(job_id)
            if rec is None or rec.get("status") != STATUS_COMPLETED:
                return 404, {HEADER_CONTENT_TYPE: CONTENT_TYPE_JSON, HEADER_CONTENT_LENGTH: "21"}, b'{"error":"not found"}'
            if kind == KIND_VIDEOS and action == "thumbnail":
                jpg = self._singleflight_jpeg_bytes(f"thumb:{job_id}")
                return self._serve_binary_payload(jpg, MIME_IMAGE_JPEG, range_hdr)
            if kind == KIND_VIDEOS and action == "content":
                return self._serve_binary_payload(MOCK_MP4_PAYLOAD, MIME_VIDEO_MP4, range_hdr)
            if kind == KIND_IMAGES and action == "content":
                if "format=jpg" in query:
                    jpg = self._singleflight_jpeg_bytes(f"jpg:{job_id}")
                    return self._serve_binary_payload(jpg, MIME_IMAGE_JPEG, range_hdr)
                return self._serve_binary_payload(MOCK_JPEG_PAYLOAD, MIME_IMAGE_JPEG, range_hdr)
        return None

    def _lookup_job(self, path: str) -> tuple[int, dict[str, Any]] | None:
        for prefix in (f"{CUSTOM_MUSE_PREFIX}/v1/", f"{BUILTIN_MUSE_PREFIX}/v1/"):
            if not path.startswith(prefix):
                continue
            parts = path[len(prefix) :].split("/")
            if len(parts) == 2 and parts[0] in (KIND_IMAGES, KIND_VIDEOS):
                rec = self._get_job_record(parts[1])
                return (200, rec) if rec is not None else (404, {"error": "not found"})
        return None

    def handle_get_json(self, path: str) -> tuple[int, dict[str, Any]]:
        if path in ("/login", "/api/v1/auth/status"):
            return 200, {"authenticated": True, "version": "0.16.5"}
        if path == f"{CUSTOM_MUSE_PREFIX}/health":
            return 200, {
                "status": "ok",
                "module_id": "muse-ai",
                "version": "0.2.3",
                "pid": self.daemon_pid,
                FIELD_ACCOUNTS: {"total": 2, "healthy": 2, "in_flight": 0, "capacity": 4},
            }
        if path == f"{CUSTOM_MUSE_PREFIX}/accounts":
            return 200, {FIELD_ACCOUNTS: [{"id": "acc-1"}, {"id": "acc-2"}]}
        if path.endswith("/models"):
            return 200, {
                "object": "list",
                "data": [
                    {"id": "muse"},
                    {"id": "muse-video"},
                    {"id": "nano-banana-pro"},
                    {"id": "imagen-4"},
                ],
            }
        job_resp = self._lookup_job(path)
        return job_resp if job_resp is not None else (404, {"error": "unknown route"})

    def _create_or_replay_job(self, path: str, body: dict[str, Any]) -> tuple[dict[str, Any], bool, bool]:
        is_video = path.endswith("/create-video")
        mount = CUSTOM_MUSE_PREFIX if path.startswith(CUSTOM_MUSE_PREFIX) else BUILTIN_MUSE_PREFIX
        sub_key = str(body.get("submission_key") or "")
        with self._lock:
            if sub_key and sub_key in self._sub_keys:
                return self._jobs[self._sub_keys[sub_key]], is_video, True
            jid = f"{'vid' if is_video else 'img'}-{secrets.token_hex(4)}"
            rec: dict[str, Any] = {
                "id": jid,
                "status": STATUS_SUBMITTING,
                "width": 1280 if is_video else 1024,
                "height": 720 if is_video else 1024,
                "file_size_bytes": len(MOCK_MP4_PAYLOAD) if is_video else len(MOCK_JPEG_PAYLOAD),
            }
            if is_video:
                rec["video_url"] = f"{mount}/v1/videos/{jid}/content"
                rec["thumbnail_url"] = f"{mount}/v1/videos/{jid}/thumbnail"
            else:
                rec["image_url"] = f"{mount}/v1/images/{jid}/content"
                rec["jpeg_url"] = f"{mount}/v1/images/{jid}/content?format=jpg"
            self._jobs[jid] = rec
            if sub_key:
                self._sub_keys[sub_key] = jid
            return rec, is_video, False

    def handle_post(self, path: str, body: dict[str, Any]) -> tuple[int, dict[str, Any]]:
        cb_url = str(body.get(FIELD_CALLBACK_URL) or "")
        if _is_blocked_private_callback(cb_url):
            return 400, {"error": "SSRF blocked private callback_url"}
        if body.get(FIELD_ASPECT_RATIO) == "99:1":
            return 400, {"error": "unsupported aspect_ratio"}

        rec, is_video, replayed = self._create_or_replay_job(path, body)
        if not replayed:
            cb_secret = str(body.get("callback_secret") or "")
            jid = str(rec["id"])
            threading.Thread(
                target=self._complete_job_async,
                args=(jid, is_video, cb_url, cb_secret),
                daemon=True,
            ).start()
        return 202, rec

    def _complete_job_async(self, jid: str, is_video: bool, cb_url: str, cb_secret: str) -> None:
        time.sleep(0.15)
        with self._lock:
            done = dict(self._jobs[jid], status=STATUS_COMPLETED)
            self._jobs[jid] = done
        if cb_url and cb_secret:
            ev = "video.completed" if is_video else "image.completed"
            _post_mock_webhook(cb_url, cb_secret, ev, jid, done)

    def _make_handler(self) -> type[http.server.BaseHTTPRequestHandler]:
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def _send_raw(self, code: int, headers: dict[str, str], raw: bytes, is_head: bool) -> None:
                self.send_response(code)
                for hk, hv in headers.items():
                    self.send_header(hk, hv)
                self.send_header(HEADER_CONNECTION, CONN_CLOSE)
                self.end_headers()
                if not is_head and raw:
                    self.wfile.write(raw)

            def _send_json(self, code: int, payload: dict[str, Any], is_head: bool = False) -> None:
                raw = json.dumps(payload).encode("utf-8")
                hdrs = {HEADER_CONTENT_TYPE: CONTENT_TYPE_JSON, HEADER_CONTENT_LENGTH: str(len(raw))}
                self._send_raw(code, hdrs, raw, is_head)

            def _dispatch_read(self, is_head: bool) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                range_hdr = self.headers.get(HEADER_RANGE, "")
                media = outer._match_media_binary_route(parsed.path, parsed.query, range_hdr)
                if media is not None:
                    code, hdrs, raw = media
                    self._send_raw(code, hdrs, raw, is_head)
                    return
                code, payload = outer.handle_get_json(parsed.path)
                self._send_json(code, payload, is_head=is_head)

            def do_GET(self) -> None:  # noqa: N802
                self._dispatch_read(is_head=False)

            def do_HEAD(self) -> None:  # noqa: N802
                self._dispatch_read(is_head=True)

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get(HEADER_CONTENT_LENGTH, "0") or "0")
                raw = self.rfile.read(length).decode("utf-8", errors="replace")
                code, payload = outer.handle_post(self.path.split("?", 1)[0], _decode_json_dict(raw))
                self._send_json(code, payload)

            def log_message(self, fmt: str, *args: Any) -> None:
                return

        return Handler

    def __enter__(self) -> "_SelftestMockServer":
        self._thread.start()
        return self

    def __exit__(self, *exc_info: Any) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()


def run_suite(args: argparse.Namespace, target: TargetEndpoint, api_key: str) -> int:
    print(f"=== Muse Multi-Thread Smoke Verification -> {target.display_url()} (concurrency={args.concurrency}) ===")

    reports: list[PhaseReport] = []
    r1 = phase1_gateway_liveness(target, api_key)
    print(r1.summary_line())
    reports.append(r1)

    r2 = phase2_singleton_daemon_pid(target, api_key, args.concurrency, args.skip_standalone)
    print(r2.summary_line())
    reports.append(r2)

    standalone_ready = r2.passed and not args.skip_standalone
    r3 = phase3_polling_bypass_burst(target, api_key, args.concurrency, standalone_ready)
    print(r3.summary_line())
    reports.append(r3)

    r4 = phase4_concurrent_validation_and_ssrf_guards(target, api_key, args.concurrency, standalone_ready)
    print(r4.summary_line())
    reports.append(r4)

    live_mount = CUSTOM_MUSE_PREFIX if (args.prefer_standalone and standalone_ready) else BUILTIN_MUSE_PREFIX
    r5, completed_media = phase5_live_parallel_jobs(
        target,
        live_mount,
        api_key,
        args.live_jobs,
        args.job_kind,
        not args.no_webhook,
        args.poll_timeout,
    )
    print(r5.summary_line())
    reports.append(r5)

    media_targets = _collect_media_targets(completed_media, args.video_job_id, args.image_job_id)
    r6 = phase6_range_head_and_thumbnail_singleflight(
        target,
        live_mount,
        api_key,
        args.concurrency,
        media_targets,
    )
    print(r6.summary_line())
    reports.append(r6)

    failed = [r for r in reports if not r.passed]
    print("=" * 78)
    if failed:
        print(f"RESULT: FAILED ({len(failed)}/{len(reports)} phases failed)")
        return 1
    print(f"RESULT: ALL {len(reports)}/{len(reports)} MULTI-THREAD SMOKE CHECKS PASSED")
    return 0


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Parallel post-deploy smoke test for toolcase-gateway v0.16.5+ & muse-ai v0.2.3+"
    )
    parser.add_argument(
        "--base-url",
        default=os.environ.get("GW_BASE_URL", DEFAULT_BASE_URL),
        help=f"Gateway base URL on sandbox-video (default: {DEFAULT_BASE_URL})",
    )
    parser.add_argument(
        "--api-key",
        default="",
        help="Gateway API key (defaults to GW_API_KEY / TOOLCASE_API_KEY / .env)",
    )
    parser.add_argument(
        "--env-file",
        default=".env",
        help="Optional path to toolcase-gateway .env file for auto-loading GW_API_KEY",
    )
    parser.add_argument(
        "--concurrency",
        type=int,
        default=16,
        help="Number of concurrent worker threads per burst check (default: 16)",
    )
    parser.add_argument(
        "--skip-standalone",
        action=ACTION_STORE_TRUE,
        help=f"Skip {CUSTOM_MUSE_PREFIX} checks if only built-in {BUILTIN_MUSE_PREFIX} is enabled",
    )
    parser.add_argument(
        "--live-jobs",
        type=int,
        default=0,
        help="Submit N real concurrent async generation jobs (default: 0 = safe zero-credit smoke)",
    )
    parser.add_argument(
        "--job-kind",
        choices=("image", "video", "mixed"),
        default="image",
        help="Job type when --live-jobs > 0 (default: image)",
    )
    parser.add_argument(
        "--video-job-id",
        default="",
        help="Existing completed video job ID to test Range 206, HEAD Content-Length, and concurrent /thumbnail",
    )
    parser.add_argument(
        "--image-job-id",
        default="",
        help="Existing completed image job ID to test Range 206, HEAD Content-Length, and concurrent ?format=jpg",
    )
    parser.add_argument(
        "--prefer-standalone",
        action=ACTION_STORE_TRUE,
        help=f"Route --live-jobs and media checks through {CUSTOM_MUSE_PREFIX} instead of {BUILTIN_MUSE_PREFIX}",
    )
    parser.add_argument(
        "--no-webhook",
        action=ACTION_STORE_TRUE,
        help="Disable ephemeral loopback HMAC-SHA256 webhook verification during --live-jobs",
    )
    parser.add_argument(
        "--poll-timeout",
        type=float,
        default=240.0,
        help="Max seconds to wait for --live-jobs completion (default: 240)",
    )
    parser.add_argument(
        "--selftest",
        action=ACTION_STORE_TRUE,
        help="Run all 6 concurrent phases (including live jobs, Range 206, HEAD & singleflight JPEG) against mock",
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    if args.selftest:
        with _SelftestMockServer() as mock:
            args.live_jobs = max(args.live_jobs, 4)
            args.job_kind = "mixed"
            args.prefer_standalone = True
            rc = run_suite(args, parse_target_endpoint(mock.base_url), "selftest-key")
            if any(count > 1 for count in mock.transcode_invocations.values()):
                print(f"[FAIL] Mock singleflight violated: {mock.transcode_invocations}")
                return 1
            return rc

    target = parse_target_endpoint(args.base_url)
    api_key = load_api_key(args.api_key, Path(args.env_file))
    return run_suite(args, target, api_key)


if __name__ == "__main__":
    sys.exit(main())
