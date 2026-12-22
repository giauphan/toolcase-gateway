#!/usr/bin/env python3
"""Unit tests for scripts/muse_vm_cron.py (status verification, auto-switch, .env atomic update)."""

from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import muse_studio_pool_filter as pool_filter  # noqa: E402
import muse_vm_checker  # noqa: E402
import muse_vm_cron as cron  # noqa: E402


class TestMuseVmCron(unittest.TestCase):
    def test_inspect_muse_ssr_html_active_and_inactive_cases(self) -> None:
        ok_html = '<html><script>self.__next_f.push([1,"{\\"hasHatchAccess\\":true,\\"waitlistStatus\\":\\"admitted\\"}"])</script></html>'
        ok, reason = cron.inspect_muse_ssr_html(ok_html, "https://muse.ai/")
        self.assertTrue(ok)
        self.assertEqual(reason, "ok")

        ok_login, reason_login = cron.inspect_muse_ssr_html(ok_html, "https://muse.ai/login")
        self.assertFalse(ok_login)
        self.assertEqual(reason_login, "cookie_expired_login_redirect")

        ok_ban, reason_ban = cron.inspect_muse_ssr_html(
            "<html><body>Your account has been suspended</body></html>", "https://muse.ai/"
        )
        self.assertFalse(ok_ban)
        self.assertIn("ban_or_verification_gate", reason_ban)

    def test_fetch_hatch_ws_tokens_mints_vm_bound_edge_jwt_and_guards_ws_403_cookie_poisoning(self) -> None:
        seen_requests: list[tuple[str, dict[str, str], dict | None]] = []

        def fake_hatch_http(
            url: str,
            *,
            headers: dict[str, str] | None = None,
            json_body: dict | None = None,
            **_kwargs,
        ):
            seen_requests.append((url, dict(headers or {}), json_body))
            if url.endswith("/api/hatch/token"):
                return (
                    200,
                    url,
                    json.dumps(
                        {
                            "token": "muse-secret-edge-eyJlive",
                            "notary_token": "endorsement.v1.signed_cvm",
                        }
                    ),
                )
            return (200, url, '{"access_token":"ABRA_SHOULD_NOT_BE_USED"}')

        tok, notary, reason = muse_vm_checker._fetch_hatch_ws_tokens(
            "https://muse.ai",
            "ee3da572-3e13-474d-9b10-2c8abf447cb3",
            "wss://ee3da572-3e13-474d-9b10-2c8abf447cb3.metaaivm.com/",
            "hatch_sess=valid_cookie",
            None,
            fake_hatch_http,
        )
        self.assertEqual(reason, "ok")
        self.assertEqual(tok, "muse-secret-edge-eyJlive")
        self.assertEqual(notary, "endorsement.v1.signed_cvm")
        self.assertEqual(len(seen_requests), 1)
        req_url, req_headers, req_body = seen_requests[0]
        self.assertEqual(req_url, "https://muse.ai/api/hatch/token")
        self.assertEqual(req_headers.get("sec-fetch-site"), "same-origin")
        self.assertEqual(
            req_body,
            {
                "vmAddress": "wss://ee3da572-3e13-474d-9b10-2c8abf447cb3.metaaivm.com/",
                "vmName": "ee3da572-3e13-474d-9b10-2c8abf447cb3",
            },
        )

        ok_ws, ws_reason, ws_notary = muse_vm_checker._check_ws_noise_upgrade(
            "https://muse.ai",
            "ee3da572-3e13-474d-9b10-2c8abf447cb3",
            "hatch_sess=valid_cookie",
            None,
            fake_hatch_http,
            ws_url="wss://ee3da572-3e13-474d-9b10-2c8abf447cb3.metaaivm.com/",
        )
        self.assertTrue(ok_ws)
        self.assertEqual(ws_reason, "ok")
        self.assertEqual(ws_notary, "endorsement.v1.signed_cvm")

        # 401 on hatch/token is permanent auth death whereas ws_auth_http_403 must NOT poison cookie_expired=1.
        self.assertTrue(pool_filter.is_permanent_cookie_failure("hatch_token_http_401"))
        self.assertFalse(pool_filter.is_permanent_cookie_failure("ws_auth_http_403"))

    def test_verify_account_status_retrieves_vm_id_and_falls_back_on_proxy_407(self) -> None:
        calls: list[tuple[str, str | None]] = []

        def fake_http(url: str, *, proxy_url: str | None = None, **_kwargs):
            calls.append((url, proxy_url))
            if url.endswith("/"):
                return (
                    200,
                    "https://muse.ai/",
                    '{"hasHatchAccess":true,"waitlistStatus":"admitted"}',
                )
            if "/api/session" in url:
                if proxy_url == "http://bad-proxy:443":
                    return (407, url, "")
                return (
                    200,
                    url,
                    json.dumps(
                        {
                            "status": "assigned",
                            "vm_id": "vm-live-999",
                            "endpoint_url": "wss://vm-live-999.metaaivm.com/",
                            "vm_state": "RUNNING",
                            "notary_token": "notary-xyz",
                        }
                    ),
                )
            return (200, url, "{}")

        res = cron.verify_account_status(
            {
                "id": "acc-1",
                "label": "acc-1@genrostore.com",
                "base_url": "https://muse.ai",
                "cookie": "hatch_sess=valid",
                "proxy_url": "http://bad-proxy:443",
            },
            fallback_proxies=["http://good-proxy:443"],
            http_fn=fake_http,
        )
        self.assertTrue(res.active)
        self.assertEqual(res.vm_id, "vm-live-999")
        self.assertEqual(res.ws_url, "wss://vm-live-999.metaaivm.com/")
        self.assertEqual(res.notary_token, "notary-xyz")
        self.assertEqual(res.proxy_used, "http://good-proxy:443")

    def test_select_primary_auto_switches_when_current_becomes_inactive(self) -> None:
        results = [
            cron.AccountCheckResult(account_id="acc-1", label="a1", active=False, reason="ban"),
            cron.AccountCheckResult(account_id="acc-2", label="a2", active=True, vm_id="vm-2"),
            cron.AccountCheckResult(account_id="acc-3", label="a3", active=True, vm_id="vm-3"),
        ]
        selected, switched = cron.select_primary_active_account(results, "acc-1")
        self.assertTrue(switched)
        self.assertIsNotNone(selected)
        assert selected is not None
        self.assertEqual(selected.account_id, "acc-2")
        self.assertEqual(selected.vm_id, "vm-2")

        results2 = [
            cron.AccountCheckResult(account_id="acc-1", label="a1", active=False, reason="ban"),
            cron.AccountCheckResult(account_id="acc-2", label="a2", active=True, vm_id="vm-2"),
            cron.AccountCheckResult(account_id="acc-3", label="a3", active=False, reason="401"),
        ]
        selected2, switched2 = cron.select_primary_active_account(results2, "acc-3")
        self.assertTrue(switched2)
        assert selected2 is not None
        self.assertEqual(selected2.account_id, "acc-2")

        selected3, switched3 = cron.select_primary_active_account(results, "acc-3")
        self.assertFalse(switched3)
        assert selected3 is not None
        self.assertEqual(selected3.account_id, "acc-3")

    def test_update_env_file_atomic_preserves_unrelated_keys(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            env_path = Path(tmp) / ".env"
            env_path.write_text(
                "# Header\nGW_LISTEN_PORT=20129\nGW_MUSEAI_VM_ID=old-vm\n",
                encoding="utf-8",
            )
            cron.update_env_file_atomic(
                env_path,
                {"GW_MUSEAI_VM_ID": "new-vm-123", "GW_MUSEAI_WS_URL": "wss://new-vm-123.metaaivm.com/"},
            )
            text = env_path.read_text(encoding="utf-8")
            self.assertIn("# Header", text)
            self.assertIn("GW_LISTEN_PORT=20129", text)
            self.assertIn("GW_MUSEAI_VM_ID=new-vm-123", text)
            self.assertIn("GW_MUSEAI_WS_URL=wss://new-vm-123.metaaivm.com/", text)

    def test_run_cycle_disables_inactive_account_and_switches_vm_id(self) -> None:
        from http.server import BaseHTTPRequestHandler, HTTPServer
        import threading
        from unittest import mock

        recorded: list[tuple[str, dict]] = []

        class _Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                ln = int(self.headers.get("Content-Length", "0"))
                payload = json.loads(self.rfile.read(ln).decode("utf-8")) if ln else {}
                recorded.append((self.path, payload))
                body = json.dumps({"ok": True}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args) -> None:
                # Suppress noisy HTTPServer request logs during tests.
                pass

        srv = HTTPServer(("127.0.0.1", 0), _Handler)
        port = srv.server_port
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                gw_dir = Path(tmp)
                state_dir = gw_dir / ".gw_state"
                state_dir.mkdir()
                (gw_dir / ".env").write_text(
                    f"GW_LISTEN_HOST=127.0.0.1\nGW_LISTEN_PORT={port}\n"
                    "GW_UI_USERNAME=admin\nGW_UI_PASSWORD=secret\n"
                    "GW_MUSEAI_VM_ID=vm-acc-1\n",
                    encoding="utf-8",
                )
                (gw_dir / "gateway_config.json").write_text(
                    json.dumps(
                        {
                            "museai_accounts": [
                                {"id": "acc-1", "label": "a1@genrostore.com", "cookie": "c1"},
                                {"id": "acc-2", "label": "a2@genrostore.com", "cookie": "c2"},
                                {"id": "acc-3", "label": "a3@genrostore.com", "cookie": "c3"},
                            ]
                        }
                    ),
                    encoding="utf-8",
                )
                (state_dir / "muse_vm_cron_state.json").write_text(
                    json.dumps({"primary_account_id": "acc-1"}), encoding="utf-8"
                )

                def fake_verify(acc, **_kw):
                    aid = acc["id"]
                    if aid == "acc-1":
                        return cron.AccountCheckResult(
                            account_id="acc-1", label="a1@genrostore.com", active=False, reason="ban"
                        )
                    return cron.AccountCheckResult(
                        account_id=aid,
                        label=acc["label"],
                        active=True,
                        vm_id=f"vm-{aid}",
                        ws_url=f"wss://vm-{aid}.metaaivm.com/",
                        reason="active",
                    )

                with mock.patch.object(cron, "verify_account_status", side_effect=fake_verify):
                    summary = cron.run_cycle(gateway_dir=gw_dir)

                self.assertTrue(summary["ok"])
                self.assertTrue(summary["switched"])
                self.assertEqual(summary["primary_account_id"], "acc-2")
                self.assertEqual(summary["GW_MUSEAI_VM_ID"], "vm-acc-2")

                env_after = cron.parse_env_file(gw_dir / ".env")
                self.assertEqual(env_after["GW_MUSEAI_VM_ID"], "vm-acc-2")
                self.assertEqual(env_after["GW_MUSEAI_COOKIE"], "c2")

                toggles = [p for path, p in recorded if path == "/api/v1/dashboard/muse/accounts/toggle"]
                updates = [p for path, p in recorded if path == "/api/v1/dashboard/muse/accounts/update"]
                self.assertEqual(toggles, [{"id": "acc-1", "enabled": False}])
                self.assertEqual([u["id"] for u in updates], ["acc-2", "acc-3"])
        finally:
            srv.shutdown()
            srv.server_close()

    def test_operator_disabled_account_stays_disabled_while_cron_disabled_recovers(self) -> None:
        from http.server import BaseHTTPRequestHandler, HTTPServer
        import threading
        from unittest import mock

        recorded: list[tuple[str, dict]] = []

        class _Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                ln = int(self.headers.get("Content-Length", "0"))
                payload = json.loads(self.rfile.read(ln).decode("utf-8")) if ln else {}
                recorded.append((self.path, payload))
                body = json.dumps({"ok": True}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args) -> None:
                # Suppress noisy HTTPServer request logs during tests.
                pass

        srv = HTTPServer(("127.0.0.1", 0), _Handler)
        port = srv.server_port
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                gw_dir = Path(tmp)
                state_dir = gw_dir / ".gw_state"
                state_dir.mkdir()
                (gw_dir / ".env").write_text(
                    f"GW_LISTEN_HOST=127.0.0.1\nGW_LISTEN_PORT={port}\n"
                    "GW_UI_USERNAME=admin\nGW_UI_PASSWORD=secret\n",
                    encoding="utf-8",
                )
                (gw_dir / "gateway_config.json").write_text(
                    json.dumps(
                        {
                            "museai_accounts": [
                                {"id": "op-off", "label": "op@genrostore.com", "cookie": "c0", "enabled": False},
                                {"id": "cron-off", "label": "cr@genrostore.com", "cookie": "c1", "enabled": False},
                                {"id": "acc-3", "label": "a3@genrostore.com", "cookie": "c3", "enabled": True},
                            ]
                        }
                    ),
                    encoding="utf-8",
                )
                (state_dir / "muse_vm_cron_state.json").write_text(
                    json.dumps({"primary_account_id": "acc-3", "auto_disabled_ids": ["cron-off"]}),
                    encoding="utf-8",
                )

                def fake_verify(acc, **_kw):
                    aid = acc["id"]
                    return cron.AccountCheckResult(
                        account_id=aid,
                        label=acc["label"],
                        active=True,
                        vm_id=f"vm-{aid}",
                        ws_url=f"wss://vm-{aid}.metaaivm.com/",
                        reason="active",
                    )

                with mock.patch.object(cron, "verify_account_status", side_effect=fake_verify):
                    summary = cron.run_cycle(gateway_dir=gw_dir)

                self.assertTrue(summary["ok"])
                updates = [p for path, p in recorded if path == "/api/v1/dashboard/muse/accounts/update"]
                self.assertEqual([u["id"] for u in updates], ["cron-off", "acc-3"])
                self.assertTrue(updates[0].get("enabled"))
                self.assertNotIn("enabled", updates[1])
                state_after = json.loads((state_dir / "muse_vm_cron_state.json").read_text(encoding="utf-8"))
                self.assertEqual(state_after["auto_disabled_ids"], [])
        finally:
            srv.shutdown()
            srv.server_close()

    def test_disk_fallback_updates_config_and_invokes_on_switch_cmd_when_api_unauthorized(self) -> None:
        from http.server import BaseHTTPRequestHandler, HTTPServer
        import threading
        from unittest import mock

        class _UnauthHandler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                body = b'{"error":{"message":"Authentication required"}}'
                self.send_response(401)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args) -> None:
                # Suppress noisy HTTPServer request logs during tests.
                pass

        srv = HTTPServer(("127.0.0.1", 0), _UnauthHandler)
        port = srv.server_port
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                gw_dir = Path(tmp)
                state_dir = gw_dir / ".gw_state"
                state_dir.mkdir()
                (gw_dir / ".env").write_text(
                    f"GW_LISTEN_HOST=127.0.0.1\nGW_LISTEN_PORT={port}\nGW_MUSEAI_VM_ID=vm-1\n",
                    encoding="utf-8",
                )
                (gw_dir / "gateway_config.json").write_text(
                    json.dumps(
                        {
                            "museai_vm_id": "vm-1",
                            "museai_accounts": [
                                {"id": "acc-1", "label": "a1@genrostore.com", "cookie": "c1", "vm_id": "vm-1", "enabled": True},
                                {"id": "acc-2", "label": "a2@genrostore.com", "cookie": "c2", "vm_id": "vm-2", "enabled": True},
                            ],
                        }
                    ),
                    encoding="utf-8",
                )
                (state_dir / "muse_vm_cron_state.json").write_text(
                    json.dumps({"primary_account_id": "acc-1"}), encoding="utf-8"
                )
                marker = gw_dir / "restarted.txt"

                def fake_verify(acc, **_kw):
                    if acc["id"] == "acc-1":
                        return cron.AccountCheckResult(account_id="acc-1", label="a1", active=False, reason="ban")
                    return cron.AccountCheckResult(
                        account_id="acc-2",
                        label="a2",
                        active=True,
                        vm_id="vm-2-fresh",
                        ws_url="wss://vm-2-fresh.metaaivm.com/",
                        reason="active",
                    )

                with mock.patch.object(cron, "verify_account_status", side_effect=fake_verify):
                    summary = cron.run_cycle(
                        gateway_dir=gw_dir,
                        on_switch_cmd=f"touch {marker}",
                    )

                self.assertFalse(summary["api_synced"])
                self.assertTrue(summary["switched"])
                self.assertEqual(summary["GW_MUSEAI_VM_ID"], "vm-2-fresh")
                self.assertTrue(marker.exists())
                cfg_after = json.loads((gw_dir / "gateway_config.json").read_text(encoding="utf-8"))
                self.assertEqual(cfg_after["museai_vm_id"], "vm-2-fresh")
                self.assertFalse(cfg_after["museai_accounts"][0]["enabled"])
                self.assertEqual(cfg_after["museai_accounts"][1]["vm_id"], "vm-2-fresh")
        finally:
            srv.shutdown()
            srv.server_close()

    def test_https_proxy_http_call_uses_curl_cfg_stdin_without_leaking_proxy_argv(self) -> None:
        import builtins
        import subprocess
        from unittest import mock

        seen_cmds: list[list[str]] = []
        seen_inputs: list[str] = []

        def fake_run(cmd, *, input="", **_kw):
            seen_cmds.append(cmd)
            seen_inputs.append(input)
            marker_arg = cmd[-1]
            marker = marker_arg.strip().split(":")[0]
            return subprocess.CompletedProcess(
                cmd,
                0,
                stdout=f'<html>ok</html>\n{marker}:200:https://muse.ai/',
                stderr="",
            )

        real_import = builtins.__import__

        def block_httpx(name, *args, **kwargs):
            if name == "httpx":
                raise ImportError("no httpx")
            return real_import(name, *args, **kwargs)

        with (
            mock.patch.object(builtins, "__import__", side_effect=block_httpx),
            mock.patch("muse_vm_checker.subprocess.run", side_effect=fake_run),
        ):
            status, eff_url, body = muse_vm_checker.http_call(
                "https://muse.ai/",
                headers={"Cookie": "hatch_sess=secret"},
                proxy_url="https://user:pass@us-buf.example.com:443",
            )

        self.assertEqual(status, 200)
        self.assertEqual(eff_url, "https://muse.ai/")
        self.assertEqual(body, "<html>ok</html>")
        self.assertFalse(any("user:pass" in part for part in seen_cmds[0]))
        self.assertIn('proxy = "https://user:pass@us-buf.example.com:443"', seen_inputs[0])

    def test_load_us_proxies_from_db_handles_ordering_filtering_and_uri_chars(self) -> None:
        import sqlite3

        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(cron.load_us_proxies_from_db(Path(tmp) / "missing.db"), [])

            db_path = Path(tmp) / "gateway?mode=rw#frag.db"
            conn = sqlite3.connect(db_path)
            conn.execute(
                "CREATE TABLE mod_proxy_guard__proxies ("
                "proxy_json TEXT, enabled INTEGER, country TEXT, failure_count INTEGER, success_count INTEGER)"
            )
            conn.executemany(
                "INSERT INTO mod_proxy_guard__proxies VALUES (?, ?, ?, ?, ?)",
                [
                    (json.dumps({"url": "https://us-best.example.com:443"}), 1, "us", 0, 10),
                    (json.dumps({"url": "https://us-second.example.com:443"}), 1, "US", 1, 50),
                    (json.dumps({"url": "https://us-disabled.example.com:443"}), 0, "US", 0, 99),
                    (json.dumps({"url": "https://de-enabled.example.com:443"}), 1, "DE", 0, 99),
                    ("not-json", 1, "US", 0, 1),
                ],
            )
            conn.commit()
            conn.close()

            proxies = cron.load_us_proxies_from_db(db_path)
            self.assertEqual(
                proxies,
                ["https://us-best.example.com:443", "https://us-second.example.com:443"],
            )

    def test_resolve_gateway_url_loopback_http_and_remote_https(self) -> None:
        self.assertEqual(
            cron._resolve_gateway_url(None, {"GW_LISTEN_HOST": "127.0.0.1", "GW_LISTEN_PORT": "28130"}),
            "http://127.0.0.1:28130",
        )
        self.assertEqual(
            cron._resolve_gateway_url(None, {"GW_LISTEN_HOST": "0.0.0.0", "GW_LISTEN_PORT": "20129"}),
            "http://127.0.0.1:20129",
        )
        self.assertEqual(
            cron._resolve_gateway_url(None, {"GW_LISTEN_HOST": "localhost", "GW_LISTEN_PORT": "28130"}),
            "http://localhost:28130",
        )
        self.assertEqual(
            cron._resolve_gateway_url(None, {"GW_LISTEN_HOST": "::1", "GW_LISTEN_PORT": "28130"}),
            f"{cron._LOOPBACK_HTTP_SCHEME}://[::1]:28130",
        )
        self.assertEqual(
            cron._resolve_gateway_url(None, {"GW_LISTEN_HOST": "gateway.example.com", "GW_LISTEN_PORT": "443"}),
            "https://gateway.example.com:443",
        )
        self.assertEqual(
            cron._resolve_gateway_url("https://custom.example.com/", {}),
            "https://custom.example.com",
        )

    def test_sync_gateway_pool_skips_unauthenticated_dashboard_posts_without_401_warning(self) -> None:
        from http.server import BaseHTTPRequestHandler, HTTPServer
        import io
        import threading
        from contextlib import redirect_stderr

        seen_paths: list[str] = []

        class AuthEnabledHandler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                seen_paths.append(f"GET {self.path}")
                payload = json.dumps({"auth_enabled": True, "authenticated": False}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def do_POST(self) -> None:  # noqa: N802
                seen_paths.append(f"POST {self.path}")
                self.send_response(401)
                self.end_headers()

            def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                return

        srv = HTTPServer(("127.0.0.1", 0), AuthEnabledHandler)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            port = srv.server_address[1]
            accounts = [{"id": "acc-1", "label": "a1@example.com", "enabled": True}]
            results = [
                cron.AccountCheckResult(
                    account_id="acc-1",
                    label="a1@example.com",
                    active=False,
                    reason="inactive",
                )
            ]
            stderr_buf = io.StringIO()
            with redirect_stderr(stderr_buf):
                synced, auto_disabled = cron._sync_gateway_pool(
                    f"http://127.0.0.1:{port}",
                    {},
                    accounts,
                    results,
                    set(),
                )
            self.assertFalse(synced)
            self.assertEqual(auto_disabled, set())
            self.assertEqual(seen_paths, ["GET /api/v1/auth/status"])
            self.assertEqual(stderr_buf.getvalue(), "")
        finally:
            srv.shutdown()
            srv.server_close()

    def test_update_env_file_atomic_quotes_cookies_with_semicolons_and_spaces(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            env_path = Path(tmp) / ".env"
            env_path.write_text(
                'GW_MUSEAI_STATIC_PROXY_URL="http://static_ip~~unmetered~rr:pw@127.0.0.1:3128"\n',
                encoding="utf-8",
            )
            cookie_val = "datr=abc123; hatch_sess=tok_xyz; wd=1920x1080"
            cron.update_env_file_atomic(
                env_path,
                {
                    "GW_MUSEAI_COOKIE": cookie_val,
                    "GW_MUSEAI_VM_ID": "vm-999",
                },
            )
            raw_text = env_path.read_text(encoding="utf-8")
            self.assertIn(f'GW_MUSEAI_COOKIE="{cookie_val}"', raw_text)
            self.assertIn("GW_MUSEAI_VM_ID=vm-999", raw_text)
            parsed = cron.parse_env_file(env_path)
            self.assertEqual(parsed["GW_MUSEAI_COOKIE"], cookie_val)
            self.assertEqual(
                parsed["GW_MUSEAI_STATIC_PROXY_URL"],
                "http://static_ip~~unmetered~rr:pw@127.0.0.1:3128",
            )


if __name__ == "__main__":
    unittest.main()
