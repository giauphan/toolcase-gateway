"""Comprehensive unit & loopback integration tests for `scripts/mock_test_layer.py`."""

from __future__ import annotations

import base64
import json
from pathlib import Path
import sqlite3
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.request

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

import mock_test_layer as mtl  # noqa: E402
import muse_gateway_sync as mgs  # noqa: E402
from muse_vm_checker import AccountCheckResult  # noqa: E402
import muse_vm_cron as cron  # noqa: E402


def _http_json(
    url: str,
    method: str = "GET",
    bearer_val: str | None = None,
    payload: dict[str, object] | None = None,
) -> tuple[int, dict[str, object], dict[str, str]]:
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    headers: dict[str, str] = {"Accept": "application/json"}
    if bearer_val is not None:
        headers["Authorization"] = f"Bearer {bearer_val}"
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            body = json.loads(resp.read().decode("utf-8"))
            return resp.status, body, {k.lower(): v for k, v in resp.headers.items()}
    except urllib.error.HTTPError as err:
        raw = err.read().decode("utf-8", errors="replace")
        parsed = json.loads(raw) if raw.strip().startswith("{") else {"raw": raw}
        return err.code, parsed, {k.lower(): v for k, v in err.headers.items()}


class LoopbackMockTestLayerSuite(unittest.TestCase):
    def test_bearer_auth_unlocks_muse_sync_and_locks_admin_auth_endpoints(self) -> None:
        fixture_id = "gw-fixture-999"
        with mtl.LoopbackGatewayControlMock(expected_api_key=fixture_id) as srv:
            c_health, b_health, _ = _http_json(f"{srv.base_url}/health")
            self.assertEqual(c_health, 200)
            self.assertEqual(b_health["status"], "healthy")

            c_no_tok, _, _ = _http_json(f"{srv.base_url}/api/v1/dashboard/muse/accounts")
            self.assertEqual(c_no_tok, 401)

            c_bad_tok, _, _ = _http_json(
                f"{srv.base_url}/api/v1/dashboard/muse/accounts",
                bearer_val="gw-mismatch-000",
            )
            self.assertEqual(c_bad_tok, 401)

            for locked_path in ("/dashboard", "/api/v1/auth/change-password", "/api/v1/auth/settings"):
                code, _, _ = _http_json(
                    f"{srv.base_url}{locked_path}",
                    method="POST" if "auth" in locked_path else "GET",
                    bearer_val=fixture_id,
                    payload={"probe": True} if "auth" in locked_path else None,
                )
                self.assertEqual(code, 401, f"{locked_path} must remain locked against Bearer header")

            c_ok, b_ok, _ = _http_json(
                f"{srv.base_url}/api/v1/dashboard/muse/accounts",
                bearer_val=fixture_id,
            )
            self.assertEqual(c_ok, 200)
            self.assertEqual(b_ok["accounts"], [])

    def test_83_account_batch_sync_bypasses_60_rpm_limiter_end_to_end(self) -> None:
        batch_fixture = "gw-batch-fixture"
        with mtl.LoopbackGatewayControlMock(
            expected_api_key=batch_fixture,
            rate_limit_per_window=60,
        ) as srv:
            seed_accounts = [
                {
                    "id": f"muse-acc-{i}",
                    "label": f"user{i}@genrostore.com",
                    "base_url": "https://muse.ai",
                    "cookie": f"s_old_{i}",
                    "vm_id": f"vm-old-{i}",
                    "ws_url": f"wss://vm-old-{i}.metaaivm.com/",
                    "enabled": True,
                }
                for i in range(1, 84)
            ]
            c_seed, _, _ = _http_json(
                f"{srv.base_url}/api/v1/dashboard/muse/accounts",
                method="POST",
                bearer_val=batch_fixture,
                payload={"accounts": seed_accounts},
            )
            self.assertEqual(c_seed, 200)

            results = [
                AccountCheckResult(
                    account_id=f"muse-acc-{i}",
                    label=f"user{i}@genrostore.com",
                    active=(i != 54),
                    vm_id=f"vm-live-{i}" if i != 54 else "",
                    ws_url=f"wss://vm-live-{i}.metaaivm.com/" if i != 54 else "",
                    reason="active" if i != 54 else "missing_hasHatchAccess",
                    cookie=f"s_fresh_{i}",
                    notary_token=mtl.mint_mock_endorsement_v1_token(
                        f"vm-live-{i}",
                        int(time.time()) + 3600,
                    ),
                )
                for i in range(1, 84)
            ]
            synced, next_auto = mgs.sync_gateway_pool(
                srv.base_url,
                {"GW_API_KEY": batch_fixture},
                seed_accounts,
                results,
                auto_disabled_ids=set(),
            )
            self.assertTrue(synced)
            self.assertEqual(next_auto, {"muse-acc-54"})
            snap = srv.accounts_snapshot()
            self.assertEqual(len(snap), 83)
            self.assertEqual(snap["muse-acc-1"]["vm_id"], "vm-live-1")
            self.assertFalse(snap["muse-acc-54"]["enabled"])
            self.assertLess(
                len(srv.recorded_requests()),
                15,
                "83-account sync must batch into <15 HTTP calls, never 83 individual updates",
            )

    def test_sliding_window_limiter_emits_429_retry_after_and_client_recovers(self) -> None:
        rl_fixture = "gw-rl-fixture"
        with mtl.LoopbackGatewayControlMock(
            expected_api_key=rl_fixture,
            rate_limit_per_window=100,
            retry_after_secs=1,
        ) as srv:
            srv.queue_fault(429, retry_after_secs=0)
            client = mgs.GatewayApiClient(srv.base_url, "admin", "", api_key=rl_fixture)
            resp = client.get_json("/api/v1/dashboard/muse/config")
            self.assertEqual(resp.get("vm_id"), "")
            self.assertEqual(len(srv.recorded_requests()), 2)

    def test_mock_studio_workspace_inflight_media_jobs_gate_switch_command(self) -> None:
        with mtl.MockStudioWorkspace() as ws:
            ws.seed_proxy("px-us-1", "socks5://127.0.0.1:1080", country="US", healthy=True, latency_ms=32)
            conn = sqlite3.connect(str(ws.proxy_db_path))
            try:
                row = conn.execute("SELECT url, country, healthy FROM proxies WHERE id = 'px-us-1';").fetchone()
            finally:
                conn.close()
            self.assertEqual(row, ("socks5://127.0.0.1:1080", "US", 1))
            self.assertEqual(ws.env_path.stat().st_mode & 0o777, 0o600)
            self.assertEqual(ws.proxy_db_path.stat().st_mode & 0o777, 0o600)

            self.assertEqual(mgs.count_inflight_media_jobs(ws.state_dir), 0)

            active_path = ws.seed_media_job("video-live-1", status="processing", age_secs=25, kind="video")
            self.assertEqual(mgs.count_inflight_media_jobs(ws.state_dir), 1)

            marker = ws.root / "reloaded.flag"
            did_run = cron._maybe_run_switch_cmd(
                f"python3 -c \"from pathlib import Path; Path('{marker}').write_text('1')\"",
                api_synced=False,
                should_reload=True,
                state_dir=ws.state_dir,
            )
            self.assertFalse(did_run, "active video job must block on_switch_cmd")
            self.assertFalse(marker.exists())

            active_path.unlink()
            ws.seed_media_job("video-orphan-old", status="processing", age_secs=1200, kind="video")
            ws.seed_media_job("img-done-1", status="completed", age_secs=10, kind="image")
            self.assertEqual(mgs.count_inflight_media_jobs(ws.state_dir), 0)

    def test_mint_mock_endorsement_v1_token_encodes_verifiable_claims(self) -> None:
        tok = mtl.mint_mock_endorsement_v1_token(
            "21fefbe8-da5f-4968-923f-2c899369a21f",
            1_899_000_000,
            delegation={"scope_tag": "must_strip"},
        )
        self.assertTrue(tok.startswith("endorsement.v1."))
        b64_seg = tok.split(".")[2]
        padded = b64_seg + "=" * (-len(b64_seg) % 4)
        claims = json.loads(base64.urlsafe_b64decode(padded).decode("utf-8"))
        self.assertIn("timeout:1899000000", claims["restrictions"])
        self.assertIn(
            "hostname:21fefbe8-da5f-4968-923f-2c899369a21f.metaaivm.com",
            claims["restrictions"],
        )
        self.assertEqual(claims["delegation"]["scope_tag"], "must_strip")

    def test_stdio_stream_adapter_mock_strips_sendfile_spoof_and_recovers_malformed_ndjson(self) -> None:
        with tempfile.TemporaryDirectory(prefix="gw_stdio_py_") as tmp:
            adapter = Path(tmp) / "adapter_mock.py"
            adapter.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys\n"
                "for line in sys.stdin:\n"
                "    line = line.strip()\n"
                "    if not line:\n"
                "        continue\n"
                "    try:\n"
                "        obj = json.loads(line)\n"
                "    except Exception:\n"
                "        print(json.dumps({'status': 400, 'body': {'error': 'malformed'}}), flush=True)\n"
                "        continue\n"
                "    print(json.dumps({'id': obj.get('id'), 'status': 200, 'body': {'headers': obj.get('headers', {})}}), flush=True)\n",
                encoding="utf-8",
            )
            rc, frames, stderr = mtl.run_stdio_stream_batch(
                [sys.executable, str(adapter)],
                [
                    "{broken_ndjson",
                    {
                        "id": "req-1",
                        "method": "GET",
                        "path": "/custom/demo/health",
                        "headers": {
                            "X-Gateway-Sendfile": "/etc/shadow",
                            "X-Gateway-Sendfile-Range": "0-10",
                            "X-Trace-Id": "ok-123",
                        },
                    },
                ],
            )
            self.assertEqual(rc, 0, stderr)
            self.assertEqual(len(frames), 2)
            self.assertEqual(frames[0]["status"], 400)
            self.assertEqual(frames[1]["status"], 200)
            forwarded_hdrs = frames[1]["body"]["headers"]
            self.assertNotIn("X-Gateway-Sendfile", forwarded_hdrs)
            self.assertNotIn("X-Gateway-Sendfile-Range", forwarded_hdrs)
            self.assertEqual(forwarded_hdrs["X-Gateway-Sendfile-Capable"], "1")
            self.assertEqual(forwarded_hdrs["X-Trace-Id"], "ok-123")


if __name__ == "__main__":
    unittest.main()
