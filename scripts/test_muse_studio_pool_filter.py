#!/usr/bin/env python3
"""Unit tests for strict old 1B/2B Studio pool eligibility, 0B eviction, dead-cookie flagging, and 7d recycling."""

from __future__ import annotations

from datetime import datetime, timedelta, timezone
import json
from pathlib import Path
import sqlite3
import sys
import tempfile
import unittest
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import muse_studio_pool_filter as pool_filter  # noqa: E402
import muse_studio_recycler as recycler  # noqa: E402
import muse_vm_cron as cron  # noqa: E402
from muse_vm_checker import AccountCheckResult  # noqa: E402


def _init_muse_state_db(db_path: Path) -> sqlite3.Connection:
    db_path.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(db_path)
    conn.execute(
        "CREATE TABLE accounts ("
        "seq_order INTEGER, genro_email TEXT, invite_code TEXT, status TEXT, "
        "token_tier TEXT, ready_for_invite INTEGER, cookie_expired INTEGER, "
        "imported_to_shopbot INTEGER, payload_json TEXT, has_profile_file INTEGER, "
        "invite_redeemed INTEGER)"
    )
    conn.commit()
    return conn


def _init_shop_db(db_path: Path) -> sqlite3.Connection:
    db_path.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(db_path)
    conn.execute(
        "CREATE TABLE inventory ("
        "id INTEGER PRIMARY KEY AUTOINCREMENT, email TEXT, status TEXT, "
        "order_id INTEGER, reserved_until TEXT)"
    )
    conn.commit()
    return conn


def _write_cookie_profile(base_dir: Path, rel_path: str, hatch_val: str) -> str:
    fp = base_dir / rel_path
    fp.parent.mkdir(parents=True, exist_ok=True)
    cookies = [{"domain": ".muse.ai", "name": "datr", "value": "d_only"}]
    if hatch_val:
        cookies.insert(0, {"domain": ".muse.ai", "name": "hatch_sess", "value": hatch_val})
    fp.write_text(json.dumps({"cookies": cookies}), encoding="utf-8")
    return rel_path


class TestMuseStudioPoolFilter(unittest.TestCase):
    def test_rejects_0b_phone_and_unredeemed_accounts(self) -> None:
        ok, reason = pool_filter.is_funded_1b_2b_account(
            invite_redeemed=0,
            ready_for_invite=1,
            invite_code="",
            token_tier="1B",
            details={"ready_for_invite_bot": True},
        )
        self.assertFalse(ok)
        self.assertEqual(reason, "unredeemed_0b_account")

        ok2, reason2 = pool_filter.is_funded_1b_2b_account(
            invite_redeemed=1,
            ready_for_invite=0,
            invite_code="ABC123",
            token_tier="1B",
            details={"token_balance": "0B tokens left"},
        )
        self.assertFalse(ok2)
        self.assertIn("zero_token_balance", reason2)

        ok3, reason3 = pool_filter.is_funded_1b_2b_account(
            invite_redeemed=1,
            ready_for_invite=0,
            invite_code="",
            token_tier="1B",
            details={},
        )
        self.assertFalse(ok3)
        self.assertEqual(reason3, "missing_invite_code_0b")

    def test_rejects_30b_4b_upgrading_and_reserved_for_upgrade(self) -> None:
        for bad_tier in ("4B", "30B", "31B", "UPGRADING_30B", "UPGRADING_4B", "0B", ""):
            ok, reason = pool_filter.is_funded_1b_2b_account(
                invite_redeemed=1,
                ready_for_invite=0,
                invite_code="CODE99",
                token_tier=bad_tier,
                details={},
            )
            self.assertFalse(ok)
            self.assertIn("disallowed_token_tier", reason)

        ok_res, reason_res = pool_filter.is_funded_1b_2b_account(
            invite_redeemed=1,
            ready_for_invite=0,
            invite_code="CODE99",
            token_tier="2B",
            details={"reserved_for_upgrade": True},
        )
        self.assertFalse(ok_res)
        self.assertEqual(reason_res, "reserved_for_upgrade")

        ok_1b, _ = pool_filter.is_funded_1b_2b_account(
            invite_redeemed=1,
            ready_for_invite=0,
            invite_code="CODE1B",
            token_tier="1B",
            details={"token_balance": "1B tokens left"},
        )
        self.assertTrue(ok_1b)

        ok_2b, _ = pool_filter.is_funded_1b_2b_account(
            invite_redeemed=1,
            ready_for_invite=0,
            invite_code="CODE2B",
            token_tier="2B",
            details={"token_balance": "2B tokens left"},
        )
        self.assertTrue(ok_2b)

    def test_is_permanent_cookie_failure_distinguishes_auth_death_from_transient_network(self) -> None:
        for dead_reason in (
            "cookie_expired_login_redirect",
            "missing_hasHatchAccess",
            "no_hatch_access_redirect",
            "ssr_http_401",
            "session_auth_http_403",
            "ws_auth_http_401",
            "ban_or_verification_gate:account suspended",
        ):
            self.assertTrue(pool_filter.is_permanent_cookie_failure(dead_reason), dead_reason)

        for transient_reason in (
            "",
            "ssr_unreachable",
            "ssr_network_error:timed out",
            "ssr_http_502",
            "session_proxy_error:407",
            "vm_unavailable:retryable",
            "ws_upgrade_error:connection reset",
        ):
            self.assertFalse(pool_filter.is_permanent_cookie_failure(transient_reason), transient_reason)

    def test_evicts_0b_accounts_restores_healthy_phone_accounts_and_retires_dead_cookies(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            reg_dir = Path(tmp) / "muse_reg"
            mconn = _init_muse_state_db(reg_dir / "cache" / "muse_state.db")
            mconn.executemany(
                "INSERT INTO accounts VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                [
                    (
                        50,
                        "legit2b@genrostore.com",
                        "ESFT7K",
                        "SUCCESS",
                        "2B",
                        0,
                        0,
                        1,
                        json.dumps({"details": {"token_balance": "2B tokens left"}}),
                        1,
                        1,
                    ),
                    (
                        10040,
                        "phone_healthy@genrostore.com",
                        "",
                        "SUCCESS",
                        "1B",
                        0,
                        0,
                        1,
                        json.dumps({"details": {"imported_target": "toolcase_gateway", "ready_for_invite_bot": False}}),
                        1,
                        0,
                    ),
                    (
                        7400,
                        "blank_dead@genrostore.com",
                        "",
                        "SUCCESS",
                        "1B",
                        0,
                        0,
                        1,
                        json.dumps({"details": {"imported_target": "toolcase_gateway"}}),
                        1,
                        0,
                    ),
                    (
                        600,
                        "tier30b@genrostore.com",
                        "INV30B",
                        "SUCCESS",
                        "30B",
                        0,
                        0,
                        1,
                        json.dumps({"details": {}}),
                        1,
                        1,
                    ),
                ],
            )
            mconn.commit()
            mconn.close()

            accounts = [
                {"id": "muse-acc-1", "label": "legit2b@genrostore.com", "enabled": True},
                {"id": "muse-acc-4", "label": "muse-live-20261216", "enabled": True},
                {"id": "muse-acc-31", "label": "phone_healthy@genrostore.com", "enabled": True},
                {"id": "muse-acc-6", "label": "blank_dead@genrostore.com", "enabled": False},
                {"id": "muse-acc-99", "label": "tier30b@genrostore.com", "enabled": True},
            ]
            kept, evicted_ids, evicted_labels = pool_filter.evict_ineligible_studio_accounts(
                accounts, muse_reg_dir=reg_dir
            )

            self.assertEqual([a["id"] for a in kept], ["muse-acc-1", "muse-acc-4"])
            self.assertEqual(evicted_ids, ["muse-acc-31", "muse-acc-6", "muse-acc-99"])
            self.assertEqual(
                evicted_labels,
                ["phone_healthy@genrostore.com", "blank_dead@genrostore.com", "tier30b@genrostore.com"],
            )

            chk = sqlite3.connect(reg_dir / "cache" / "muse_state.db")
            r_phone = chk.execute(
                "SELECT ready_for_invite, imported_to_shopbot, cookie_expired, payload_json "
                "FROM accounts WHERE genro_email='phone_healthy@genrostore.com'"
            ).fetchone()
            self.assertEqual(r_phone[:3], (1, 0, 0))
            self.assertTrue(json.loads(r_phone[3])["details"]["ready_for_invite_bot"])
            self.assertNotIn("imported_target", json.loads(r_phone[3])["details"])

            r_dead = chk.execute(
                "SELECT ready_for_invite, cookie_expired FROM accounts WHERE genro_email='blank_dead@genrostore.com'"
            ).fetchone()
            self.assertEqual(r_dead, (0, 1))
            chk.close()

    def test_replenishes_only_old_1b_2b_in_seq_order_asc_deduplicates_cookies_and_reserves_shop(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reg_dir = root / "muse_reg"
            shop_db = root / "shop.db"
            state_dir = root / ".gw_state"

            c_phone = _write_cookie_profile(reg_dir, "profiles/phone.json", "sess_phone_0b")
            c_30b = _write_cookie_profile(reg_dir, "profiles/30b.json", "sess_30b")
            c_sold = _write_cookie_profile(reg_dir, "profiles/sold.json", "sess_sold")
            c_shared_a = _write_cookie_profile(reg_dir, "profiles/sh_a.json", "sess_ambiguous_shared")
            c_shared_b = _write_cookie_profile(reg_dir, "profiles/sh_b.json", "sess_ambiguous_shared")
            c_dup_existing = _write_cookie_profile(reg_dir, "profiles/dup_ex.json", "sess_existing")
            c_old14 = _write_cookie_profile(reg_dir, "profiles/old14.json", "sess_old_14")
            c_old16 = _write_cookie_profile(reg_dir, "profiles/old16.json", "sess_old_16")
            c_old2b_free = _write_cookie_profile(reg_dir, "profiles/old2b.json", "sess_old_2b_free")

            mconn = _init_muse_state_db(reg_dir / "cache" / "muse_state.db")
            mconn.executemany(
                "INSERT INTO accounts VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                [
                    (9999, "phone0b@genrostore.com", "", "SUCCESS", "1B", 1, 0, 0, json.dumps({"cookies_file": c_phone}), 1, 0),
                    (5, "acc30b@genrostore.com", "C30B", "SUCCESS", "30B", 0, 0, 1, json.dumps({"cookies_file": c_30b}), 1, 1),
                    (11, "sold1b@genrostore.com", "CSOLD", "SUCCESS", "1B", 0, 0, 1, json.dumps({"cookies_file": c_sold}), 1, 1),
                    (4, "shared4@genrostore.com", "CSH4", "SUCCESS", "1B", 0, 0, 1, json.dumps({"cookies_file": c_shared_a}), 1, 1),
                    (6, "shared6@genrostore.com", "CSH6", "SUCCESS", "1B", 0, 0, 1, json.dumps({"cookies_file": c_shared_b}), 1, 1),
                    (12, "dup_existing@genrostore.com", "CDUP", "SUCCESS", "1B", 0, 0, 1, json.dumps({"cookies_file": c_dup_existing}), 1, 1),
                    (14, "old14@genrostore.com", "C14", "SUCCESS", "1B", 0, 0, 1, json.dumps({"cookies_file": c_old14}), 1, 1),
                    (16, "old16@genrostore.com", "C16", "SUCCESS", "1B", 0, 0, 1, json.dumps({"cookies_file": c_old16}), 1, 1),
                    (50, "old2bfree@genrostore.com", "C2B", "SUCCESS", "2B", 0, 0, 1, json.dumps({"cookies_file": c_old2b_free}), 1, 1),
                ],
            )
            mconn.commit()
            mconn.close()

            sconn = _init_shop_db(shop_db)
            sconn.executemany(
                "INSERT INTO inventory (email, status, order_id) VALUES (?, ?, ?)",
                [
                    ("sold1b@genrostore.com", "SOLD", 101),
                    ("old14@genrostore.com", "AVAILABLE", None),
                    ("old16@genrostore.com", "AVAILABLE", None),
                ],
            )
            sconn.commit()
            sconn.close()

            accounts = [
                {
                    "id": "muse-acc-2",
                    "label": "existing@genrostore.com",
                    "cookie": "hatch_sess=sess_existing",
                    "proxy_url": "http://residential~US~museacc2~muse~unmetered:pw@127.0.0.1:3128",
                    "vm_id": "vm-existing",
                    "enabled": True,
                }
            ]
            results = [
                AccountCheckResult(
                    account_id="muse-acc-2",
                    label="existing@genrostore.com",
                    active=True,
                    vm_id="vm-existing",
                    reason="active",
                )
            ]

            def fake_verify(cand, **_kw):
                lbl = cand["label"]
                return AccountCheckResult(
                    account_id=cand["id"],
                    label=lbl,
                    active=True,
                    vm_id=f"vm-{lbl.split('@')[0]}",
                    ws_url=f"wss://vm-{lbl.split('@')[0]}.metaaivm.com/",
                    reason="active",
                )

            added = pool_filter.replenish_old_1b_2b_studio_pool(
                cfg_data={},
                accounts=accounts,
                results=results,
                muse_reg_dir=reg_dir,
                fallback_proxies=[],
                state_dir=state_dir,
                target_active=4,
                max_add_per_run=5,
                shop_db=shop_db,
                verify_fn=fake_verify,
            )

            self.assertEqual(
                added,
                ["old2bfree@genrostore.com", "old14@genrostore.com", "old16@genrostore.com"],
            )
            self.assertEqual([a["id"] for a in accounts], ["muse-acc-2", "muse-acc-1", "muse-acc-3", "muse-acc-4"])

            mchk = sqlite3.connect(reg_dir / "cache" / "muse_state.db")
            phone_st = mchk.execute(
                "SELECT ready_for_invite, imported_to_shopbot FROM accounts WHERE genro_email='phone0b@genrostore.com'"
            ).fetchone()
            self.assertEqual(phone_st, (1, 0))
            mchk.close()

            schk = sqlite3.connect(shop_db)
            statuses = dict(schk.execute("SELECT email, status FROM inventory").fetchall())
            self.assertEqual(statuses["old14@genrostore.com"], "RESERVED")
            self.assertEqual(statuses["old16@genrostore.com"], "RESERVED")
            self.assertEqual(statuses["sold1b@genrostore.com"], "SOLD")
            schk.close()

    def test_auto_flags_cookie_expired_on_dead_or_missing_cookies_but_preserves_transient_errors(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            reg_dir = root / "muse_reg"
            state_dir = root / ".gw_state"

            c_no_hatch = _write_cookie_profile(reg_dir, "profiles/no_hatch.json", "")
            c_dead_ssr = _write_cookie_profile(reg_dir, "profiles/dead_ssr.json", "sess_dead_ssr")
            c_transient = _write_cookie_profile(reg_dir, "profiles/transient.json", "sess_transient")
            c_good = _write_cookie_profile(reg_dir, "profiles/good.json", "sess_good")

            mconn = _init_muse_state_db(reg_dir / "cache" / "muse_state.db")
            mconn.executemany(
                "INSERT INTO accounts VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                [
                    (1, "nohatch@genrostore.com", "C1", "SUCCESS", "1B", 0, 0, 1, json.dumps({"cookies_file": c_no_hatch}), 1, 1),
                    (2, "deadssr@genrostore.com", "C2", "SUCCESS", "1B", 0, 0, 1, json.dumps({"cookies_file": c_dead_ssr}), 1, 1),
                    (3, "transient@genrostore.com", "C3", "SUCCESS", "1B", 0, 0, 1, json.dumps({"cookies_file": c_transient}), 1, 1),
                    (4, "good1b@genrostore.com", "C4", "SUCCESS", "1B", 0, 0, 1, json.dumps({"cookies_file": c_good}), 1, 1),
                ],
            )
            mconn.commit()
            mconn.close()

            def fake_verify(cand, **_kw):
                lbl = cand["label"]
                if lbl == "deadssr@genrostore.com":
                    return AccountCheckResult(account_id=cand["id"], label=lbl, active=False, reason="missing_hasHatchAccess")
                if lbl == "transient@genrostore.com":
                    return AccountCheckResult(account_id=cand["id"], label=lbl, active=False, reason="session_proxy_error:timeout")
                return AccountCheckResult(account_id=cand["id"], label=lbl, active=True, vm_id="vm-good-4", reason="active")

            accounts: list[dict] = []
            results: list[AccountCheckResult] = []
            added = pool_filter.replenish_old_1b_2b_studio_pool(
                cfg_data={},
                accounts=accounts,
                results=results,
                muse_reg_dir=reg_dir,
                fallback_proxies=[],
                state_dir=state_dir,
                target_active=1,
                max_add_per_run=2,
                shop_db=root / "no_shop.db",
                verify_fn=fake_verify,
            )

            self.assertEqual(added, ["good1b@genrostore.com"])
            with sqlite3.connect(reg_dir / "cache" / "muse_state.db") as chk:
                rows = {
                    em: (ce, json.loads(pj).get("details") or {})
                    for em, ce, pj in chk.execute("SELECT genro_email, cookie_expired, payload_json FROM accounts")
                }
            self.assertEqual(rows["nohatch@genrostore.com"][0], 1)
            self.assertEqual(rows["nohatch@genrostore.com"][1]["last_studio_probe_reason"], "missing_hatch_sess_in_profile")
            self.assertEqual(rows["deadssr@genrostore.com"][0], 1)
            self.assertEqual(rows["deadssr@genrostore.com"][1]["last_studio_probe_reason"], "missing_hasHatchAccess")
            # Transient proxy timeout must NOT mark cookie_expired=1
            self.assertEqual(rows["transient@genrostore.com"][0], 0)
            self.assertEqual(rows["good1b@genrostore.com"][0], 0)

    def test_recycle_7d_cooldown_restores_shop_inventory_after_elapsed_window(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            shop_db = root / "shop.db"
            state_dir = root / ".gw_state"
            sconn = _init_shop_db(shop_db)
            sconn.execute("INSERT INTO inventory (email, status, order_id) VALUES ('old1b@genrostore.com', 'AVAILABLE', NULL)")
            sconn.commit()
            sconn.close()

            t0 = datetime(2026, 12, 18, 12, 0, tzinfo=timezone.utc)
            self.assertTrue(recycler.reserve_1b_for_studio("old1b@genrostore.com", shop_db=shop_db, state_dir=state_dir, now=t0))
            self.assertTrue(recycler.mark_recycled_1b_cooldown("old1b@genrostore.com", state_dir=state_dir, now=t0))

            early = recycler.reconcile_recycled_1b_returns(shop_db=shop_db, state_dir=state_dir, now=t0 + timedelta(days=6))
            self.assertEqual(early, [])

            returned = recycler.reconcile_recycled_1b_returns(
                shop_db=shop_db, state_dir=state_dir, now=t0 + timedelta(days=7, minutes=1)
            )
            self.assertEqual(returned, ["old1b@genrostore.com"])
            with sqlite3.connect(shop_db) as schk:
                st = schk.execute("SELECT status FROM inventory WHERE email='old1b@genrostore.com'").fetchone()[0]
            self.assertEqual(st, "AVAILABLE")

    def test_run_cycle_evicts_0b_flags_dead_pool_cookies_and_fills_old_1b_2b(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            gw_dir = root / "gw"
            state_dir = gw_dir / ".gw_state"
            reg_dir = root / "reg"
            state_dir.mkdir(parents=True)

            (gw_dir / ".env").write_text("GW_LISTEN_HOST=127.0.0.1\nGW_LISTEN_PORT=29999\n", encoding="utf-8")
            (gw_dir / "gateway_config.json").write_text(
                json.dumps(
                    {
                        "museai_accounts": [
                            {"id": "muse-acc-1", "label": "keep2b@genrostore.com", "cookie": "hatch_sess=keep2b", "enabled": True},
                            {"id": "muse-acc-2", "label": "expired1b@genrostore.com", "cookie": "hatch_sess=exp1b", "enabled": True},
                            {"id": "muse-acc-31", "label": "phone0b@genrostore.com", "cookie": "hatch_sess=phone0b", "enabled": True},
                        ]
                    }
                ),
                encoding="utf-8",
            )

            gwdb = sqlite3.connect(state_dir / "gateway.db")
            gwdb.execute("CREATE TABLE accounts (id TEXT, provider TEXT)")
            gwdb.execute("CREATE TABLE mod_muse_ai__account (id TEXT PRIMARY KEY, label TEXT)")
            gwdb.executemany(
                "INSERT INTO mod_muse_ai__account VALUES (?, ?)",
                [("muse-acc-1", "keep2b@genrostore.com"), ("muse-acc-31", "phone0b@genrostore.com")],
            )
            gwdb.commit()
            gwdb.close()

            c_old1b = _write_cookie_profile(reg_dir, "profiles/old1b.json", "sess_old1b")
            mconn = _init_muse_state_db(reg_dir / "cache" / "muse_state.db")
            mconn.executemany(
                "INSERT INTO accounts VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                [
                    (50, "keep2b@genrostore.com", "K2B", "SUCCESS", "2B", 0, 0, 1, json.dumps({"details": {}}), 1, 1),
                    (60, "expired1b@genrostore.com", "EXP1", "SUCCESS", "1B", 0, 0, 1, json.dumps({"details": {}}), 1, 1),
                    (
                        10044,
                        "phone0b@genrostore.com",
                        "",
                        "SUCCESS",
                        "1B",
                        0,
                        0,
                        1,
                        json.dumps({"details": {"imported_target": "toolcase_gateway"}}),
                        1,
                        0,
                    ),
                    (18, "old1b@genrostore.com", "OLD18", "SUCCESS", "1B", 0, 0, 1, json.dumps({"cookies_file": c_old1b}), 1, 1),
                ],
            )
            mconn.commit()
            mconn.close()

            def fake_verify(acc, **_kw):
                if acc["label"] == "expired1b@genrostore.com":
                    return AccountCheckResult(
                        account_id=acc["id"],
                        label=acc["label"],
                        active=False,
                        reason="cookie_expired_login_redirect",
                    )
                return AccountCheckResult(
                    account_id=acc["id"],
                    label=acc["label"],
                    active=True,
                    vm_id=f"vm-{acc['id']}",
                    ws_url=f"wss://vm-{acc['id']}.metaaivm.com/",
                    reason="active",
                )

            with (
                mock.patch.object(cron, "verify_account_status", side_effect=fake_verify),
                mock.patch.object(pool_filter, "DEFAULT_SHOP_DB_PATH", root / "no_shop.db"),
            ):
                summary = cron.run_cycle(
                    gateway_dir=gw_dir,
                    muse_reg_dir=reg_dir,
                    target_active=2,
                    max_add_per_run=2,
                )

            self.assertTrue(summary["ok"])
            self.assertEqual(summary["evicted_ids"], ["muse-acc-31"])
            self.assertEqual(summary["active_count"], 2)

            with sqlite3.connect(reg_dir / "cache" / "muse_state.db") as mchk:
                ce_exp = mchk.execute(
                    "SELECT cookie_expired FROM accounts WHERE genro_email='expired1b@genrostore.com'"
                ).fetchone()[0]
            self.assertEqual(ce_exp, 1)


if __name__ == "__main__":
    unittest.main()
