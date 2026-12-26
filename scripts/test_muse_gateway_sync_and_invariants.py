"""Unit & loopback mock server tests for muse_gateway_sync.py, muse_vm_cron.py, and verify_museai_invariants.py."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import unittest

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

import muse_gateway_sync as mgs  # noqa: E402
from muse_vm_checker import AccountCheckResult  # noqa: E402
import muse_vm_cron as cron  # noqa: E402
import verify_museai_invariants as vmi  # noqa: E402


class MuseGatewaySyncAndInvariantsTests(unittest.TestCase):
    def test_write_text_atomic_0600_sets_strict_owner_permissions(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "nested" / "config.json"
            mgs.write_text_atomic_0600(target, '{"ok": true}\n')
            self.assertTrue(target.is_file())
            self.assertEqual(target.stat().st_mode & 0o777, 0o600)
            self.assertEqual(json.loads(target.read_text(encoding="utf-8")), {"ok": True})

    def test_sync_gateway_config_disk_disables_dead_reenables_auto_disabled_and_preserves_manual(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cfg_path = Path(tmp) / "gateway.json"
            accounts = [
                {"id": "acc-live", "enabled": False, "vm_id": "old", "ws_url": "wss://old"},
                {"id": "acc-manual-off", "enabled": False, "vm_id": "m", "ws_url": "wss://m"},
                {"id": "acc-dead", "enabled": True, "vm_id": "d", "ws_url": "wss://d"},
            ]
            results = [
                AccountCheckResult(
                    account_id="acc-live",
                    label="Live",
                    active=True,
                    vm_id="vm-new",
                    ws_url="wss://hatch.metaaivm.com/v1/noise",
                    reason="ok",
                    cookie="datr=fresh;",
                    notary_token="nt_fresh",
                ),
                AccountCheckResult(
                    account_id="acc-manual-off",
                    label="ManualOff",
                    active=True,
                    vm_id="vm-ignored",
                    ws_url="wss://hatch.metaaivm.com/v1/noise",
                    reason="ok",
                ),
                AccountCheckResult(
                    account_id="acc-dead",
                    label="Dead",
                    active=False,
                    vm_id="",
                    ws_url="",
                    reason="HTTP 403 cookie expired",
                ),
            ]
            cfg_data: dict[str, object] = {}
            changed, next_auto = mgs.sync_gateway_config_disk(
                cfg_path,
                cfg_data,
                accounts,
                results,
                auto_disabled_ids={"acc-live"},
                primary=results[0],
            )
            self.assertTrue(changed)
            self.assertEqual(next_auto, {"acc-dead"})
            saved = json.loads(cfg_path.read_text(encoding="utf-8"))
            by_id = {a["id"]: a for a in saved["museai_accounts"]}
            self.assertTrue(by_id["acc-live"]["enabled"])
            self.assertEqual(by_id["acc-live"]["vm_id"], "vm-new")
            self.assertFalse(by_id["acc-manual-off"]["enabled"])
            self.assertEqual(by_id["acc-manual-off"]["vm_id"], "m")
            self.assertFalse(by_id["acc-dead"]["enabled"])
            self.assertEqual(saved["museai_vm_id"], "vm-new")

    def test_notary_only_disk_refresh_writes_token_without_reporting_structural_change(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cfg_path = Path(tmp) / "gateway.json"
            accounts = [
                {
                    "id": "acc-1",
                    "enabled": True,
                    "vm_id": "vm-stable",
                    "ws_url": "wss://vm-stable.metaaivm.com/",
                    "cookie": "hatch_sess=stable;",
                    "notary_token": "endorsement.v1.old_ts",
                }
            ]
            results = [
                AccountCheckResult(
                    account_id="acc-1",
                    label="Stable",
                    active=True,
                    vm_id="vm-stable",
                    ws_url="wss://vm-stable.metaaivm.com/",
                    reason="active",
                    cookie="hatch_sess=stable;",
                    notary_token="endorsement.v1.new_ts_15m_later",
                )
            ]
            cfg_data: dict[str, object] = {
                "museai_vm_id": "vm-stable",
                "museai_ws_url": "wss://vm-stable.metaaivm.com/",
                "museai_cookie": "hatch_sess=stable;",
                "museai_notary_token": "endorsement.v1.old_ts",
            }
            structural_changed, next_auto = mgs.sync_gateway_config_disk(
                cfg_path,
                cfg_data,
                accounts,
                results,
                auto_disabled_ids=set(),
                primary=results[0],
            )
            self.assertFalse(
                structural_changed,
                "Volatile 15-minute notary_token rotation must NOT trigger structural_changed / pm2 restart",
            )
            self.assertEqual(next_auto, set())
            saved = json.loads(cfg_path.read_text(encoding="utf-8"))
            self.assertEqual(saved["museai_notary_token"], "endorsement.v1.new_ts_15m_later")
            self.assertEqual(saved["museai_accounts"][0]["notary_token"], "endorsement.v1.new_ts_15m_later")

    def test_sync_gateway_pool_authenticates_with_gw_api_key_bearer_and_upserts_404_replenished_account(
        self,
    ) -> None:
        calls: list[tuple[str, str, str, dict[str, object]]] = []
        known_ids = {"acc-existing", "acc-dead"}

        class _BearerDashboardMock(BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                auth = self.headers.get("Authorization", "")
                ln = int(self.headers.get("Content-Length", "0"))
                payload = json.loads(self.rfile.read(ln).decode("utf-8")) if ln else {}
                calls.append((self.command, self.path, auth, payload))
                if auth != "Bearer gw-cron-secret-999":
                    self.send_response(401)
                    self.end_headers()
                    return
                if self.path == "/api/v1/dashboard/muse/accounts/update" and payload.get("id") not in known_ids:
                    self.send_response(404)
                    self.end_headers()
                    self.wfile.write(b'{"error":{"message":"Muse account not found"}}')
                    return
                if self.path == "/api/v1/dashboard/muse/accounts":
                    for item in payload.get("accounts", []):
                        known_ids.add(item["id"])
                out = b'{"ok":true}'
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(out)))
                self.end_headers()
                self.wfile.write(out)

            def log_message(self, *_args: object) -> None:
                return

        srv = HTTPServer(("127.0.0.1", 0), _BearerDashboardMock)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            port = srv.server_address[1]
            accounts = [
                {"id": "acc-existing", "label": "e@genrostore.com", "cookie": "c_ex", "enabled": True},
                {"id": "acc-replenished", "label": "r@genrostore.com", "cookie": "c_new", "enabled": True},
                {"id": "acc-dead", "label": "d@genrostore.com", "cookie": "c_dead", "enabled": True},
            ]
            results = [
                AccountCheckResult("acc-existing", "e@genrostore.com", True, "vm-ex", "wss://vm-ex.metaaivm.com/"),
                AccountCheckResult("acc-replenished", "r@genrostore.com", True, "vm-new", "wss://vm-new.metaaivm.com/"),
                AccountCheckResult("acc-dead", "d@genrostore.com", False, "", "", reason="cookie_expired"),
            ]
            ok, next_auto = mgs.sync_gateway_pool(
                f"http://127.0.0.1:{port}",
                {"GW_API_KEY": "gw-cron-secret-999"},
                accounts,
                results,
                auto_disabled_ids=set(),
                evicted_ids=["acc-evicted"],
            )
            self.assertTrue(ok)
            self.assertEqual(next_auto, {"acc-dead"})
            self.assertIn("acc-replenished", known_ids)
            paths = [p for _, p, _, _ in calls]
            self.assertIn("/api/v1/dashboard/muse/accounts/remove", paths)
            self.assertIn("/api/v1/dashboard/muse/accounts", paths)
            self.assertIn("/api/v1/dashboard/muse/accounts/toggle", paths)
            self.assertTrue(all(auth == "Bearer gw-cron-secret-999" for _, _, auth, _ in calls))
        finally:
            srv.shutdown()
            srv.server_close()

    def test_inflight_media_job_guard_blocks_on_switch_cmd_while_video_or_image_is_rendering(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            state_dir = base / ".gw_state"
            vdir = state_dir / "video_jobs"
            idir = state_dir / "image_jobs"
            vdir.mkdir(parents=True)
            idir.mkdir(parents=True)
            now = time.time()

            # Completed, failed, submission_unknown, and stale (>900s) records must NOT block.
            (vdir / "video-done.json").write_text(
                json.dumps({"status": "completed", "created_at": now - 10, "last_activity_at": now - 5}),
                encoding="utf-8",
            )
            (vdir / "video-stale.json").write_text(
                json.dumps({"status": "processing", "created_at": now - 2000, "last_activity_at": now - 1500}),
                encoding="utf-8",
            )
            self.assertEqual(mgs.count_inflight_media_jobs(state_dir, now_epoch=now), 0)

            # Active rendering job (`processing`, 14s old — matching msj_d597acaf3f75!) MUST block `on_switch_cmd`!
            active_file = vdir / "video-12a1cfac.json"
            active_file.write_text(
                json.dumps({"status": "processing", "created_at": now - 14, "last_activity_at": now - 2}),
                encoding="utf-8",
            )
            self.assertEqual(mgs.count_inflight_media_jobs(state_dir, now_epoch=now), 1)

            marker = base / "killed_render.marker"
            ran = cron._maybe_run_switch_cmd(
                f"touch {marker}",
                api_synced=False,
                should_reload=True,
                state_dir=state_dir,
            )
            self.assertFalse(ran)
            self.assertFalse(marker.exists(), "on-switch-cmd MUST NEVER run while a video job is in-flight")

            # Once the job finishes (`completed`), reload is permitted when needed.
            active_file.write_text(
                json.dumps({"status": "completed", "created_at": now - 14, "last_activity_at": now}),
                encoding="utf-8",
            )
            ran_after = cron._maybe_run_switch_cmd(
                f"touch {marker}",
                api_synced=False,
                should_reload=True,
                state_dir=state_dir,
            )
            self.assertTrue(ran_after)
            self.assertTrue(marker.exists())

    def test_clear_stale_gateway_db_muse_accounts_prunes_only_stale_muse_rows(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            db_path = Path(tmp) / "gateway.db"
            conn = sqlite3.connect(db_path)
            conn.execute("CREATE TABLE accounts (id TEXT PRIMARY KEY, provider TEXT)")
            conn.execute("CREATE TABLE mod_muse_ai__account (id TEXT PRIMARY KEY)")
            conn.execute("CREATE TABLE mod_proxy_guard__state (id TEXT PRIMARY KEY)")
            conn.executemany(
                "INSERT INTO accounts VALUES (?, ?)",
                [("m1", "muse"), ("o1", "openai")],
            )
            conn.executemany(
                "INSERT INTO mod_muse_ai__account VALUES (?)",
                [("keep-1",), ("stale-2",)],
            )
            conn.execute("INSERT INTO mod_proxy_guard__state VALUES ('pg-1')")
            conn.commit()
            conn.close()

            mgs.clear_stale_gateway_db_muse_accounts(db_path, valid_ids={"keep-1"})

            conn = sqlite3.connect(db_path)
            self.assertEqual(
                conn.execute("SELECT id, provider FROM accounts").fetchall(),
                [("o1", "openai")],
            )
            self.assertEqual(
                conn.execute("SELECT id FROM mod_muse_ai__account").fetchall(),
                [("keep-1",)],
            )
            self.assertEqual(
                conn.execute("SELECT id FROM mod_proxy_guard__state").fetchall(),
                [("pg-1",)],
            )
            conn.close()

    def test_bearer_and_port_helpers_handle_quotes_and_invalid_ports(self) -> None:
        sample_val = "dummy-unit-test-val"
        hdrs = mgs._resolve_api_bearer_headers({"GATEWAY_API_KEY": f'  "{sample_val}"  '})
        auth_val = str(hdrs.get("Authorization") or "")
        self.assertTrue(auth_val.endswith(sample_val))
        self.assertEqual(len(auth_val.split()), 2)
        self.assertEqual(mgs._resolve_local_gateway_port({"GW_LISTEN_PORT": "20129"}), 20129)
        self.assertEqual(mgs._resolve_local_gateway_port({"GW_LISTEN_PORT": "99999"}), 28130)
        self.assertEqual(mgs._resolve_local_gateway_port({"GW_LISTEN_PORT": "bad"}), 28130)

    def test_is_test_only_rust_file_classification(self) -> None:
        base = Path("/repo/src")
        self.assertFalse(vmi.is_test_only_rust_file(base / "config" / "store.rs", base))
        self.assertFalse(vmi.is_test_only_rust_file(base / "storage" / "mod.rs", base))
        self.assertTrue(vmi.is_test_only_rust_file(base / "storage" / "sqlite_tests.rs", base))
        self.assertTrue(vmi.is_test_only_rust_file(base / "foo" / "tests.rs", base))
        self.assertTrue(vmi.is_test_only_rust_file(base / "tests" / "helper.rs", base))

    def test_verify_museai_invariants_cli_and_panic_stripper(self) -> None:
        sample = """
        pub fn safe_fn(x: Option<i32>) -> i32 {
            // comment mentioning .unwrap() and panic!("ignored")
            let msg = "string with .expect() inside";
            let _ = msg;
            x.unwrap_or(7)
        }
        #[cfg(test)]
        mod tests {
            #[test]
            fn ok_in_test() {
                Some(1).unwrap();
            }
        }
        """
        stripped = vmi.strip_cfg_test_and_comments(sample)
        for _, pat in vmi.FORBIDDEN_PROD_PATTERNS:
            self.assertIsNone(pat.search(stripped))

        proc = subprocess.run(
            [sys.executable, str(_SCRIPT_DIR / "verify_museai_invariants.py")],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        self.assertIn("[OK] verify_museai_invariants [toolcase-gateway (full src/)]", proc.stdout)


if __name__ == "__main__":
    unittest.main()
