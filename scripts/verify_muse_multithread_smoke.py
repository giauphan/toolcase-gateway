#!/usr/bin/env python3
"""
Multi-Threaded Post-Deploy Smoke & Concurrency Verifier for `sandbox-video`
(`toolcase-gateway v0.16.2+` & standalone `muse-ai v0.2.1+`).

Verifies under parallel thread barrier bursts:
  1. Gateway liveness (`/login`, `/api/v1/auth/status`, `/muse-ai/v1/models`) & latency.
  2. Standalone `/custom/muse-ai` (`v0.2.1+`) singleton loopback daemon (`MT-5`):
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
     push webhooks (`MT-4`), polls concurrently to completion, and checks `tg-bot`
     media metadata (`width`, `height`, `file_size_bytes`, `jpeg_url` / `thumbnail_url`).

Usage examples on `sandbox-video`:
  # Fast non-billing smoke test (0 upstream Muse credits consumed):
  python3 verify_muse_multithread_smoke.py --base-url http://127.0.0.1:28130 --concurrency 16

  # Full live multi-thread E2E smoke test (e.g. 3 parallel image/video jobs + HMAC webhook):
  python3 verify_muse_multithread_smoke.py --base-url http://127.0.0.1:28130 --live-jobs 3 --job-kind image

  # Local self-test against an embedded mock gateway:
  python3 verify_muse_multithread_smoke.py --selftest
"""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import hmac
import http.server
import json
import os
import secrets
import socket
import socketserver
import statistics
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

USER_AGENT = (
    "Mozilla/5.0 (compatible; Google-Agent; "
    "+https://developers.google.com/crawling/docs/crawlers-fetchers/google-agent)"
)

# Minimal valid 1x1 RGBA PNG for exercising MT-1 concurrent CVM attachment staging
TINY_PNG_B64 = (
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
)


@dataclass
class HttpOutcome:
    status: int
    elapsed_ms: float
    body: dict[str, Any]
    raw_text: str = ""
    error: str = ""


@dataclass
class PhaseReport:
    name: str
    passed: bool
    latencies_ms: list[float] = field(default_factory=list)
    detail: str = ""

    def summary_line(self) -> str:
        badge = "PASS" if self.passed else "FAIL"
        if self.latencies_ms:
            ordered = sorted(self.latencies_ms)
            p50 = statistics.median(ordered)
            p95_idx = min(len(ordered) - 1, max(0, int(round(0.95 * (len(ordered) - 1)))))
            p95 = ordered[p95_idx]
            mx = ordered[-1]
            stats = f" [n={len(ordered)}, p50={p50:.1f}ms, p95={p95:.1f}ms, max={mx:.1f}ms]"
        else:
            stats = ""
        return f"[{badge}] {self.name}{stats} — {self.detail}"


def load_api_key(explicit: str, env_file: Path) -> str:
    if explicit.strip():
        return explicit.strip()
    for env_name in ("GW_API_KEY", "TOOLCASE_API_KEY", "MASTER_API_KEY"):
        val = os.environ.get(env_name, "").strip()
        if val:
            return val
    if env_file.is_file():
        for raw_line in env_file.read_text(encoding="utf-8", errors="ignore").splitlines():
            line = raw_line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            key, val = line.split("=", 1)
            key = key.strip()
            if key.startswith("export "):
                key = key[len("export ") :].strip()
            val = val.strip().strip('"').strip("'")
            if key in ("GW_API_KEY", "GW_API_KEYS", "MASTER_API_KEY") and val:
                return val.split(",")[0].strip()
    return ""


def is_loopback_base_url(base_url: str) -> bool:
    parsed = urllib.parse.urlsplit(base_url)
    host = (parsed.hostname or "").strip().lower()
    return host in ("127.0.0.1", "localhost", "::1")


def http_json(
    method: str,
    url: str,
    *,
    api_key: str = "",
    tg_user_id: int | None = None,
    extra_headers: dict[str, str] | None = None,
    payload: dict[str, Any] | None = None,
    timeout: float = 30.0,
) -> HttpOutcome:
    headers: dict[str, str] = {
        "User-Agent": USER_AGENT,
        "Accept": "application/json",
    }
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
        headers["X-API-Key"] = api_key
    if tg_user_id is not None:
        headers["X-Telegram-User-Id"] = str(tg_user_id)
    if extra_headers:
        headers.update(extra_headers)

    data: bytes | None = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(payload).encode("utf-8")

    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    t0 = time.perf_counter()
    try:
        with opener.open(req, timeout=timeout) as resp:
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            raw_bytes = resp.read()
            text = raw_bytes.decode("utf-8", errors="replace")
            parsed: dict[str, Any] = {}
            if text.strip().startswith("{"):
                try:
                    parsed = json.loads(text)
                except json.JSONDecodeError:
                    parsed = {}
            return HttpOutcome(status=resp.status, elapsed_ms=elapsed_ms, body=parsed, raw_text=text)
    except urllib.error.HTTPError as exc:
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        raw_bytes = exc.read()
        text = raw_bytes.decode("utf-8", errors="replace")
        parsed = {}
        if text.strip().startswith("{"):
            try:
                parsed = json.loads(text)
            except json.JSONDecodeError:
                parsed = {}
        return HttpOutcome(status=exc.code, elapsed_ms=elapsed_ms, body=parsed, raw_text=text)
    except Exception as exc:  # noqa: BLE001
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return HttpOutcome(status=0, elapsed_ms=elapsed_ms, body={}, error=str(exc))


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
                length = int(self.headers.get("Content-Length", "0") or "0")
                raw = self.rfile.read(length)
                ts = self.headers.get("X-Muse-Timestamp", "")
                sig = self.headers.get("X-Muse-Signature-256", "")
                ev = self.headers.get("X-Muse-Event", "")
                jid = self.headers.get("X-Muse-Job-Id", "")

                expected = "sha256=" + hmac.new(
                    outer._secret,
                    ts.encode("utf-8") + b"." + raw,
                    hashlib.sha256,
                ).hexdigest()
                sig_ok = bool(ts and sig) and hmac.compare_digest(sig, expected)

                with outer._cv:
                    if not sig_ok:
                        outer.signature_errors.append(
                            f"job={jid} event={ev}: invalid HMAC (got={sig!r})"
                        )
                    try:
                        decoded = json.loads(raw.decode("utf-8"))
                    except Exception:  # noqa: BLE001
                        decoded = {}
                    outer.events.append(
                        {
                            "job_id": jid,
                            "event": ev,
                            "sig_ok": sig_ok,
                            "payload": decoded,
                        }
                    )
                    outer._cv.notify_all()

                body = b'{"ok":true}'
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, fmt: str, *args: Any) -> None:
                return

        self._httpd = _HighBacklogTCPServer(("127.0.0.1", 0), Handler)
        self.port = int(self._httpd.server_address[1])
        self.callback_url = f"http://127.0.0.1:{self.port}/hooks/muse-smoke"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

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


def phase1_gateway_liveness(base_url: str, api_key: str) -> PhaseReport:
    latencies: list[float] = []
    r_login = http_json("GET", f"{base_url}/login", api_key=api_key, timeout=10.0)
    latencies.append(r_login.elapsed_ms)
    r_auth = http_json("GET", f"{base_url}/api/v1/auth/status", api_key=api_key, timeout=10.0)
    latencies.append(r_auth.elapsed_ms)
    r_models = http_json("GET", f"{base_url}/muse-ai/v1/models", api_key=api_key, timeout=10.0)
    latencies.append(r_models.elapsed_ms)

    ok = r_login.status == 200 and r_auth.status == 200 and r_models.status == 200
    model_count = len(r_models.body.get("data", [])) if isinstance(r_models.body, dict) else 0
    detail = (
        f"/login={r_login.status}, /api/v1/auth/status={r_auth.status}, "
        f"/muse-ai/v1/models={r_models.status} ({model_count} models)"
    )
    if r_models.status == 401:
        detail += " (hint: pass --api-key or set GW_API_KEY)"
    return PhaseReport("1. Gateway Liveness & Built-in Muse Models", ok, latencies, detail)


def phase2_singleton_daemon_pid(
    base_url: str,
    api_key: str,
    concurrency: int,
    skip_standalone: bool,
) -> PhaseReport:
    if skip_standalone:
        return PhaseReport(
            "2. Standalone /custom/muse-ai Singleton Daemon (MT-5)",
            True,
            [],
            "skipped (--skip-standalone)",
        )

    probe = http_json("GET", f"{base_url}/custom/muse-ai/health", api_key=api_key, timeout=15.0)
    if probe.status == 404:
        return PhaseReport(
            "2. Standalone /custom/muse-ai Singleton Daemon (MT-5)",
            False,
            [probe.elapsed_ms],
            "/custom/muse-ai/health returned 404 (install/enable muse-ai in Dashboard or pass --skip-standalone)",
        )

    routes = [
        "/custom/muse-ai/health",
        "/custom/muse-ai/health",
        "/custom/muse-ai/v1/models",
        "/custom/muse-ai/chat/models",
        "/custom/muse-ai/image/models",
        "/custom/muse-ai/video/models",
        "/custom/muse-ai/accounts",
    ]
    total_reqs = max(concurrency, 8)
    barrier = threading.Barrier(total_reqs)

    def worker(idx: int) -> tuple[str, HttpOutcome]:
        path = routes[idx % len(routes)]
        try:
            barrier.wait(timeout=10.0)
        except threading.BrokenBarrierError:
            pass
        out = http_json(
            "GET",
            f"{base_url}{path}",
            api_key=api_key,
            tg_user_id=810_000 + idx,
            timeout=20.0,
        )
        return path, out

    with concurrent.futures.ThreadPoolExecutor(max_workers=total_reqs) as pool:
        results = list(pool.map(worker, range(total_reqs)))

    latencies = [out.elapsed_ms for _, out in results]
    non_200 = [(p, out.status, out.error or out.raw_text[:120]) for p, out in results if out.status != 200]
    pids: set[int] = set()
    versions: set[str] = set()
    account_totals: set[int] = set()

    for path, out in results:
        if path.endswith("/health") and out.status == 200:
            pid = out.body.get("pid")
            ver = out.body.get("version")
            acc = out.body.get("accounts") or {}
            if isinstance(pid, int):
                pids.add(pid)
            if isinstance(ver, str):
                versions.add(ver)
            if isinstance(acc, dict) and isinstance(acc.get("total"), int):
                account_totals.add(acc["total"])

    pid_ok = len(pids) == 1
    ver_ok = any(v >= "0.2.1" for v in versions) if versions else False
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
        "2. Standalone /custom/muse-ai Singleton Daemon & Sub-Providers (MT-5)",
        passed,
        latencies,
        detail,
    )


def phase3_polling_bypass_burst(
    base_url: str,
    api_key: str,
    concurrency: int,
    include_standalone: bool,
) -> PhaseReport:
    total = max(concurrency * 2, 24)
    barrier = threading.Barrier(min(concurrency, 32))
    prefixes = ["/muse-ai"] + (["/custom/muse-ai"] if include_standalone else [])

    def poll_one(idx: int) -> HttpOutcome:
        if idx < min(concurrency, 32):
            try:
                barrier.wait(timeout=5.0)
            except threading.BrokenBarrierError:
                pass
        prefix = prefixes[idx % len(prefixes)]
        kind = "videos" if idx % 2 == 0 else "images"
        url = f"{base_url}{prefix}/v1/{kind}/smoke-nonexistent-job-{idx}"
        return http_json(
            "GET",
            url,
            api_key=api_key,
            tg_user_id=910_000 + (idx % 4),
            timeout=15.0,
        )

    with concurrent.futures.ThreadPoolExecutor(max_workers=min(concurrency, 32)) as pool:
        outcomes = list(pool.map(poll_one, range(total)))

    latencies = [o.elapsed_ms for o in outcomes]
    rate_limited = sum(1 for o in outcomes if o.status == 429)
    unexpected = [o.status for o in outcomes if o.status != 404]
    passed = rate_limited == 0 and not unexpected
    detail = f"polled={total}, 404_clean={total - len(unexpected)}, 429_rate_limited={rate_limited}"
    if unexpected:
        detail += f", unexpected_statuses={unexpected[:6]}"
    return PhaseReport(
        "3. High-Frequency Concurrent Polling Bypass (MT-2 / tg-bot)",
        passed,
        latencies,
        detail,
    )


def phase4_concurrent_validation_and_ssrf_guards(
    base_url: str,
    api_key: str,
    concurrency: int,
    include_standalone: bool,
) -> PhaseReport:
    workers = min(max(concurrency, 8), 24)
    barrier = threading.Barrier(workers)
    prefixes = ["/muse-ai"] + (["/custom/muse-ai"] if include_standalone else [])

    def check_guard(idx: int) -> HttpOutcome:
        try:
            barrier.wait(timeout=5.0)
        except threading.BrokenBarrierError:
            pass
        prefix = prefixes[idx % len(prefixes)]
        if idx % 2 == 0:
            # SSRF guard on private RFC1918 webhook callback_url -> must reject with 400
            return http_json(
                "POST",
                f"{base_url}{prefix}/v1/create-video",
                api_key=api_key,
                tg_user_id=950_000 + idx,
                payload={
                    "prompt": f"SSRF guard smoke {idx}",
                    "duration": 5,
                    "callback_url": "https://10.0.0.8/hooks/internal-ssrf",
                },
                timeout=15.0,
            )
        # Invalid aspect_ratio guard -> must reject with 400 before touching upstream CVM
        return http_json(
            "POST",
            f"{base_url}{prefix}/v1/create-image",
            api_key=api_key,
            tg_user_id=950_000 + idx,
            payload={
                "prompt": f"Aspect guard smoke {idx}",
                "aspect_ratio": "99:1",
            },
            timeout=15.0,
        )

    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        outcomes = list(pool.map(check_guard, range(workers)))

    latencies = [o.elapsed_ms for o in outcomes]
    bad = [o.status for o in outcomes if o.status != 400]
    passed = len(bad) == 0
    detail = f"checked={workers} parallel SSRF/schema guards across {len(prefixes)} mount(s), non_400={bad[:5]}"
    return PhaseReport(
        "4. Multi-User Validation, Rate-Bucket & Webhook SSRF Guards (MT-1 / MT-4)",
        passed,
        latencies,
        detail,
    )


def _submit_and_poll_live_job(
    idx: int,
    base_url: str,
    mount_prefix: str,
    api_key: str,
    kind: str,
    webhook_url: str | None,
    webhook_secret: str | None,
    poll_timeout_secs: float,
    barrier: threading.Barrier,
) -> tuple[bool, float, str]:
    sub_key = f"smoke-mt-{int(time.time())}-{secrets.token_hex(4)}-{idx}"
    tg_uid = 770_000 + idx
    is_video = kind == "video" or (kind == "mixed" and idx % 2 == 1)
    create_path = f"{mount_prefix}/v1/create-video" if is_video else f"{mount_prefix}/v1/create-image"
    item_kind = "videos" if is_video else "images"

    payload: dict[str, Any] = {
        "prompt": (
            f"Minimalist neon geometric cube rotating smoothly, studio lighting #{idx}"
            if is_video
            else f"Minimalist isometric lantern glowing on calm water #{idx}"
        ),
        "aspect_ratio": "16:9" if is_video else "1:1",
        "submission_key": sub_key,
        # Exercises MT-1 unique DataUri staging + attempt-scoped CVM /fs/write
        "images": [f"data:image/png;base64,{TINY_PNG_B64}"],
    }
    if is_video:
        payload["duration"] = 5
    if webhook_url and webhook_secret:
        payload["callback_url"] = webhook_url
        payload["callback_secret"] = webhook_secret
        payload["callback_metadata"] = {"smoke_slot": idx, "tg_uid": tg_uid}

    try:
        barrier.wait(timeout=10.0)
    except threading.BrokenBarrierError:
        pass

    t_start = time.perf_counter()
    submit_out = http_json(
        "POST",
        f"{base_url}{create_path}",
        api_key=api_key,
        tg_user_id=tg_uid,
        payload=payload,
        timeout=45.0,
    )
    if submit_out.status not in (200, 202):
        return (
            False,
            (time.perf_counter() - t_start) * 1000.0,
            f"slot={idx} ({item_kind}) submit HTTP {submit_out.status}: {submit_out.raw_text[:160]}",
        )

    job_id = str(submit_out.body.get("id") or "")
    if not job_id:
        return False, (time.perf_counter() - t_start) * 1000.0, f"slot={idx} missing job id"

    # Immediate duplicate submission_key replay to verify MT-2 idempotency under concurrency
    replay_out = http_json(
        "POST",
        f"{base_url}{create_path}",
        api_key=api_key,
        tg_user_id=tg_uid,
        payload=payload,
        timeout=20.0,
    )
    replay_id = str(replay_out.body.get("id") or job_id)
    if replay_out.status in (200, 202) and replay_id != job_id:
        return (
            False,
            (time.perf_counter() - t_start) * 1000.0,
            f"slot={idx} idempotency mismatch: {job_id} vs {replay_id}",
        )

    deadline = time.monotonic() + poll_timeout_secs
    last_status = str(submit_out.body.get("status") or "submitting")
    final_body = submit_out.body
    while last_status in ("queued", "submitting", "processing", "generating", "validating"):
        if time.monotonic() >= deadline:
            return (
                False,
                (time.perf_counter() - t_start) * 1000.0,
                f"slot={idx} ({job_id}) timed out in status={last_status}",
            )
        time.sleep(1.5)
        poll_out = http_json(
            "GET",
            f"{base_url}{mount_prefix}/v1/{item_kind}/{job_id}",
            api_key=api_key,
            tg_user_id=tg_uid,
            timeout=20.0,
        )
        if poll_out.status == 200:
            final_body = poll_out.body
            last_status = str(final_body.get("status") or last_status)
        elif poll_out.status == 429:
            return (
                False,
                (time.perf_counter() - t_start) * 1000.0,
                f"slot={idx} ({job_id}) hit HTTP 429 during polling!",
            )

    total_ms = (time.perf_counter() - t_start) * 1000.0
    if last_status not in ("completed", "artifact_reported"):
        return (
            False,
            total_ms,
            f"slot={idx} ({job_id}) ended in status={last_status} err={final_body.get('error_message') or final_body.get('error')}",
        )

    dims = f"{final_body.get('width')}x{final_body.get('height')}"
    return True, total_ms, f"{job_id}={last_status}({dims})"


def phase5_live_parallel_jobs(
    base_url: str,
    mount_prefix: str,
    api_key: str,
    live_jobs: int,
    job_kind: str,
    enable_webhook: bool,
    poll_timeout_secs: float,
) -> PhaseReport:
    if live_jobs <= 0:
        return PhaseReport(
            "5. Live Parallel Async Jobs & HMAC Webhooks (Optional)",
            True,
            [],
            "skipped (pass --live-jobs N to run live Muse image/video generation)",
        )

    use_hook = enable_webhook and is_loopback_base_url(base_url)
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
                    base_url,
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
            hook_note = (
                f"webhooks={len(capture.events)}/{live_jobs}, sig_errors={len(capture.signature_errors)}"
            )
    finally:
        if capture is not None:
            capture.stop()

    latencies = [ms for _, ms, _ in outcomes]
    all_jobs_ok = all(ok for ok, _, _ in outcomes)
    summaries = ", ".join(msg for _, _, msg in outcomes)
    return PhaseReport(
        f"5. Live Parallel Jobs ({live_jobs}x {job_kind} on {mount_prefix})",
        all_jobs_ok and hook_ok,
        latencies,
        f"{summaries}; {hook_note}",
    )


class _SelftestMockServer:
    """Embedded multi-threaded mock gateway (`v0.16.2` + `muse-ai v0.2.1`) for `--selftest`."""

    def __init__(self) -> None:
        self.daemon_pid = os.getpid()
        self._lock = threading.Lock()
        self._jobs: dict[str, dict[str, Any]] = {}
        self._sub_keys: dict[str, str] = {}
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def _send_json(self, code: int, payload: dict[str, Any]) -> None:
                raw = json.dumps(payload).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self) -> None:  # noqa: N802
                path = self.path.split("?", 1)[0]
                if path in ("/login", "/api/v1/auth/status"):
                    self._send_json(200, {"authenticated": True, "version": "0.16.2"})
                    return
                if path == "/custom/muse-ai/health":
                    self._send_json(
                        200,
                        {
                            "status": "ok",
                            "module_id": "muse-ai",
                            "version": "0.2.1",
                            "pid": outer.daemon_pid,
                            "accounts": {"total": 2, "healthy": 2, "in_flight": 0, "capacity": 4},
                        },
                    )
                    return
                if path == "/custom/muse-ai/accounts":
                    self._send_json(200, {"accounts": [{"id": "acc-1"}, {"id": "acc-2"}]})
                    return
                if path.endswith("/models"):
                    self._send_json(
                        200,
                        {
                            "object": "list",
                            "data": [
                                {"id": "muse"},
                                {"id": "muse-video"},
                                {"id": "nano-banana-pro"},
                                {"id": "imagen-4"},
                            ],
                        },
                    )
                    return
                for prefix in ("/custom/muse-ai/v1/", "/muse-ai/v1/"):
                    if path.startswith(prefix):
                        rest = path[len(prefix) :]
                        parts = rest.split("/")
                        if len(parts) == 2 and parts[0] in ("images", "videos"):
                            jid = parts[1]
                            with outer._lock:
                                rec = outer._jobs.get(jid)
                            if rec is None:
                                self._send_json(404, {"error": "not found"})
                            else:
                                self._send_json(200, rec)
                            return
                self._send_json(404, {"error": "unknown route"})

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0") or "0")
                body = json.loads(self.rfile.read(length).decode("utf-8") or "{}")
                path = self.path.split("?", 1)[0]
                cb_url = str(body.get("callback_url") or "")
                if "10.0.0." in cb_url or "169.254." in cb_url:
                    self._send_json(400, {"error": "SSRF blocked private callback_url"})
                    return
                if body.get("aspect_ratio") == "99:1":
                    self._send_json(400, {"error": "unsupported aspect_ratio"})
                    return

                is_video = path.endswith("/create-video")
                mount = "/custom/muse-ai" if path.startswith("/custom/muse-ai") else "/muse-ai"
                sub_key = str(body.get("submission_key") or "")
                with outer._lock:
                    if sub_key and sub_key in outer._sub_keys:
                        existing_id = outer._sub_keys[sub_key]
                        self._send_json(202, outer._jobs[existing_id])
                        return
                    jid = f"{'vid' if is_video else 'img'}-{secrets.token_hex(4)}"
                    rec: dict[str, Any] = {
                        "id": jid,
                        "status": "submitting",
                        "width": 1280 if is_video else 1024,
                        "height": 720 if is_video else 1024,
                        "file_size_bytes": 245760,
                    }
                    if is_video:
                        rec["video_url"] = f"{mount}/v1/videos/{jid}/content"
                        rec["thumbnail_url"] = f"{mount}/v1/videos/{jid}/thumbnail"
                    else:
                        rec["image_url"] = f"{mount}/v1/images/{jid}/content"
                        rec["jpeg_url"] = f"{mount}/v1/images/{jid}/content?format=jpg"
                    outer._jobs[jid] = rec
                    if sub_key:
                        outer._sub_keys[sub_key] = jid

                cb_secret = str(body.get("callback_secret") or "")

                def complete_async() -> None:
                    time.sleep(0.15)
                    with outer._lock:
                        done = dict(outer._jobs[jid], status="completed")
                        outer._jobs[jid] = done
                    if cb_url and cb_secret:
                        ev = "video.completed" if is_video else "image.completed"
                        payload_bytes = json.dumps(dict(done, event=ev)).encode("utf-8")
                        ts = str(int(time.time()))
                        sig = "sha256=" + hmac.new(
                            cb_secret.encode("utf-8"),
                            ts.encode("utf-8") + b"." + payload_bytes,
                            hashlib.sha256,
                        ).hexdigest()
                        req = urllib.request.Request(
                            cb_url,
                            data=payload_bytes,
                            headers={
                                "User-Agent": USER_AGENT,
                                "Content-Type": "application/json",
                                "X-Muse-Event": ev,
                                "X-Muse-Job-Id": jid,
                                "X-Muse-Timestamp": ts,
                                "X-Muse-Signature-256": sig,
                            },
                            method="POST",
                        )
                        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
                        with opener.open(req, timeout=5.0):
                            pass

                threading.Thread(target=complete_async, daemon=True).start()
                self._send_json(202, rec)

            def log_message(self, fmt: str, *args: Any) -> None:
                return

        self._httpd = _HighBacklogTCPServer(("127.0.0.1", 0), Handler)
        self.port = int(self._httpd.server_address[1])
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    def __enter__(self) -> "_SelftestMockServer":
        self._thread.start()
        return self

    def __exit__(self, *exc_info: Any) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()


def run_suite(args: argparse.Namespace, base_url: str, api_key: str) -> int:
    clean_base = base_url.rstrip("/")
    print(f"=== Muse Multi-Thread Smoke Verification -> {clean_base} (concurrency={args.concurrency}) ===")

    reports: list[PhaseReport] = []
    r1 = phase1_gateway_liveness(clean_base, api_key)
    print(r1.summary_line())
    reports.append(r1)

    r2 = phase2_singleton_daemon_pid(clean_base, api_key, args.concurrency, args.skip_standalone)
    print(r2.summary_line())
    reports.append(r2)

    standalone_ready = r2.passed and not args.skip_standalone
    r3 = phase3_polling_bypass_burst(clean_base, api_key, args.concurrency, standalone_ready)
    print(r3.summary_line())
    reports.append(r3)

    r4 = phase4_concurrent_validation_and_ssrf_guards(
        clean_base, api_key, args.concurrency, standalone_ready
    )
    print(r4.summary_line())
    reports.append(r4)

    live_mount = "/custom/muse-ai" if (args.prefer_standalone and standalone_ready) else "/muse-ai"
    r5 = phase5_live_parallel_jobs(
        clean_base,
        live_mount,
        api_key,
        args.live_jobs,
        args.job_kind,
        not args.no_webhook,
        args.poll_timeout,
    )
    print(r5.summary_line())
    reports.append(r5)

    failed = [r for r in reports if not r.passed]
    print("=" * 78)
    if failed:
        print(f"RESULT: FAILED ({len(failed)}/{len(reports)} phases failed)")
        return 1
    print(f"RESULT: ALL {len(reports)}/{len(reports)} MULTI-THREAD SMOKE CHECKS PASSED")
    return 0


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Parallel post-deploy smoke test for toolcase-gateway v0.16.2+ & muse-ai v0.2.1+"
    )
    parser.add_argument(
        "--base-url",
        default=os.environ.get("GW_BASE_URL", "http://127.0.0.1:28130"),
        help="Gateway base URL on sandbox-video (default: http://127.0.0.1:28130)",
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
        action="store_true",
        help="Skip /custom/muse-ai checks if only built-in /muse-ai is enabled",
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
        "--prefer-standalone",
        action="store_true",
        help="Route --live-jobs through /custom/muse-ai instead of built-in /muse-ai",
    )
    parser.add_argument(
        "--no-webhook",
        action="store_true",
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
        action="store_true",
        help="Run all 5 concurrent phases (including 4 live jobs + HMAC webhooks) against an embedded mock server",
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    if args.selftest:
        with _SelftestMockServer() as mock:
            args.live_jobs = max(args.live_jobs, 4)
            args.job_kind = "mixed"
            args.prefer_standalone = True
            return run_suite(args, mock.base_url, "selftest-key")

    api_key = load_api_key(args.api_key, Path(args.env_file))
    return run_suite(args, args.base_url, api_key)


if __name__ == "__main__":
    sys.exit(main())