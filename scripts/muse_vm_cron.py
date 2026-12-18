#!/usr/bin/env python3
"""Cronjob orchestrator: verifies Muse AI accounts, updates GW_MUSEAI_VM_ID,
evicts blank 0B accounts, replenishes only funded old 1B/2B accounts, and syncs
active/inactive states with Toolcase Gateway.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from datetime import datetime, timezone
import http.cookiejar
import json
import os
from pathlib import Path
import shlex
import sqlite3
import subprocess
import sys
import tempfile
import time
from typing import Any
import urllib.error
import urllib.request

from muse_studio_pool_filter import (  # noqa: E402
    evict_ineligible_studio_accounts,
    replenish_old_1b_2b_studio_pool,
)
from muse_vm_checker import (  # noqa: E402
    AccountCheckResult,
    extract_vm_and_ws_from_session,
    inspect_muse_ssr_html,
    is_valid_vm_id,
    select_primary_active_account,
    verify_account_status,
)

__all__ = [
    "AccountCheckResult",
    "GatewayApiClient",
    "evict_ineligible_studio_accounts",
    "extract_vm_and_ws_from_session",
    "inspect_muse_ssr_html",
    "is_valid_vm_id",
    "load_us_proxies_from_db",
    "parse_env_file",
    "replenish_old_1b_2b_studio_pool",
    "run_cycle",
    "select_primary_active_account",
    "update_env_file_atomic",
    "verify_account_status",
]


def parse_env_file(path: Path) -> dict[str, str]:
    env: dict[str, str] = {}
    if not path.exists():
        return env
    for raw_line in path.read_text(encoding="utf-8").splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        k, v = k.strip(), v.strip()
        if len(v) >= 2 and ((v[0] == '"' and v[-1] == '"') or (v[0] == "'" and v[-1] == "'")):
            v = v[1:-1]
        env[k] = v
    return env


def _write_text_atomic_0600(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", dir=str(path.parent))
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(content)
        os.chmod(tmp_name, 0o600)
        os.replace(tmp_name, path)
    finally:
        if os.path.exists(tmp_name):
            try:
                os.unlink(tmp_name)
            except OSError:
                pass


def _format_env_value(val: str) -> str:
    """Double-quote .env values containing characters that break strict dotenv parsers."""
    needs_quote = any(ch in val for ch in (" ", "\t", ";", "#", '"', "'", "\\", "\n", "\r"))
    if not needs_quote:
        return val
    escaped = val.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n").replace("\r", "")
    return f'"{escaped}"'


def update_env_file_atomic(path: Path, updates: dict[str, str]) -> None:
    """Update key=value pairs in an .env file atomically while preserving unrelated lines."""
    existing_lines = path.read_text(encoding="utf-8").splitlines() if path.exists() else []
    remaining = dict(updates)
    out_lines: list[str] = []

    for line in existing_lines:
        stripped = line.strip()
        if not stripped or stripped.startswith("#") or "=" not in line:
            out_lines.append(line)
            continue
        key = line.split("=", 1)[0].strip()
        if key in remaining:
            out_lines.append(f"{key}={_format_env_value(remaining.pop(key))}")
        else:
            out_lines.append(line)

    for key, val in remaining.items():
        out_lines.append(f"{key}={_format_env_value(val)}")

    _write_text_atomic_0600(path, "\n".join(out_lines) + "\n")


def load_us_proxies_from_db(db_path: Path) -> list[str]:
    try:
        resolved_path = db_path.resolve()
    except OSError:
        return []
    if not resolved_path.is_file():
        return []
    proxies: list[str] = []
    try:
        with closing(sqlite3.connect(resolved_path)) as conn:
            conn.execute("PRAGMA query_only = ON")
            rows = conn.execute(
                "SELECT proxy_json FROM mod_proxy_guard__proxies "
                "WHERE enabled=1 AND UPPER(country)='US' "
                "ORDER BY failure_count ASC, success_count DESC LIMIT 25"
            ).fetchall()
        for (raw_json,) in rows:
            try:
                url = str(json.loads(raw_json).get("url") or "").strip()
                if url:
                    proxies.append(url)
            except (ValueError, TypeError):
                continue
    except sqlite3.Error:
        return []
    blocked_vpn = ("surfshark.", "totallyacdn.", "windscribe.")
    non_vpn = [u for u in proxies if not any(v in u.lower() for v in blocked_vpn)]
    pool = non_vpn if non_vpn else proxies
    pool.sort(key=lambda u: 0 if ("bifrost" in u.lower() or "resi" in u.lower()) else 1)
    return pool[:4]


_LOOPBACK_HTTP_SCHEME = "http"


def _resolve_gateway_url(gateway_url: str | None, env: dict[str, str]) -> str:
    """Resolve the gateway base URL, using HTTP only for loopback hosts and HTTPS otherwise."""
    if gateway_url:
        return gateway_url.rstrip("/")
    host = (env.get("GW_LISTEN_HOST") or "127.0.0.1").strip() or "127.0.0.1"
    port = (env.get("GW_LISTEN_PORT") or "28130").strip() or "28130"
    if host in {"0.0.0.0", "127.0.0.1"}:
        return f"http://127.0.0.1:{port}"
    if host == "localhost":
        return f"http://localhost:{port}"
    if host in {"::1", "[::1]"}:
        return f"{_LOOPBACK_HTTP_SCHEME}://[::1]:{port}"
    return f"https://{host}:{port}"


class GatewayApiClient:
    """Minimal authenticated client for Toolcase Gateway dashboard endpoints."""

    def __init__(self, base_url: str, username: str, password: str) -> None:
        self.base_url = base_url.rstrip("/")
        self.username = username
        self.password = password
        self.jar = http.cookiejar.CookieJar()
        self.opener = urllib.request.build_opener(
            urllib.request.ProxyHandler({}),
            urllib.request.HTTPCookieProcessor(self.jar),
        )

    def login(self) -> None:
        if self.password:
            self.post_json("/api/v1/auth/login", {"username": self.username, "password": self.password})

    def get_json(self, path: str) -> dict[str, Any]:
        req = urllib.request.Request(
            f"{self.base_url}{path}",
            headers={"Accept": "application/json"},
            method="GET",
        )
        with self.opener.open(req, timeout=15.0) as resp:
            return json.loads(resp.read().decode("utf-8"))

    def auth_required(self) -> bool:
        try:
            status = self.get_json("/api/v1/auth/status")
            return bool(status.get("auth_enabled"))
        except Exception:
            return False

    def post_json(self, path: str, payload: dict[str, Any]) -> dict[str, Any]:
        body = json.dumps(payload).encode("utf-8")
        req = urllib.request.Request(
            f"{self.base_url}{path}",
            data=body,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with self.opener.open(req, timeout=15.0) as resp:
            return json.loads(resp.read().decode("utf-8"))


def _sync_single_account_via_api(
    client: GatewayApiClient,
    acc: dict[str, Any],
    res: AccountCheckResult,
    auto_disabled_ids: set[str],
    next_auto_disabled: set[str],
) -> None:
    is_enabled_in_cfg = acc.get("enabled", True) is not False
    if res.active:
        if not is_enabled_in_cfg and res.account_id not in auto_disabled_ids:
            return
        upd: dict[str, Any] = {"id": res.account_id, "vm_id": res.vm_id, "ws_url": res.ws_url}
        if res.account_id in auto_disabled_ids:
            upd["enabled"] = True
            next_auto_disabled.discard(res.account_id)
        if res.cookie:
            upd["cookie"] = res.cookie
        if res.notary_token:
            upd["notary_token"] = res.notary_token
        client.post_json("/api/v1/dashboard/muse/accounts/update", upd)
        return
    if is_enabled_in_cfg or res.account_id in auto_disabled_ids:
        if is_enabled_in_cfg:
            client.post_json(
                "/api/v1/dashboard/muse/accounts/toggle",
                {"id": res.account_id, "enabled": False},
            )
        next_auto_disabled.add(res.account_id)


def _sync_gateway_pool(
    gateway_url: str,
    env: dict[str, str],
    accounts: list[dict[str, Any]],
    results: list[AccountCheckResult],
    auto_disabled_ids: set[str],
    evicted_ids: list[str] | None = None,
) -> tuple[bool, set[str]]:
    next_auto_disabled = set(auto_disabled_ids)
    try:
        username = (env.get("GW_UI_USERNAME") or os.environ.get("GW_UI_USERNAME") or "admin").strip()
        password = (env.get("GW_UI_PASSWORD") or os.environ.get("GW_UI_PASSWORD") or "").strip()
        client = GatewayApiClient(gateway_url, username, password)
        if not password and client.auth_required():
            return False, next_auto_disabled
        client.login()
        for eid in evicted_ids or []:
            try:
                client.post_json("/api/v1/dashboard/muse/accounts/remove", {"id": eid})
            except Exception:
                pass
        for acc, res in zip(accounts, results):
            _sync_single_account_via_api(client, acc, res, auto_disabled_ids, next_auto_disabled)
        return True, next_auto_disabled
    except Exception as exc:
        print(f"[warn] gateway API sync failed (falling back to disk config/.env sync): {exc}", file=sys.stderr)
        return False, next_auto_disabled


def _apply_disk_result_to_account(
    acc: dict[str, Any],
    res: AccountCheckResult,
    auto_disabled_ids: set[str],
    next_auto_disabled: set[str],
) -> bool:
    changed = False
    is_enabled_in_cfg = acc.get("enabled", True) is not False
    if res.active:
        if not is_enabled_in_cfg and res.account_id not in auto_disabled_ids:
            return False
        if res.account_id in auto_disabled_ids:
            acc["enabled"] = True
            next_auto_disabled.discard(res.account_id)
            changed = True
        for field, new_val in (
            ("vm_id", res.vm_id),
            ("ws_url", res.ws_url),
            ("cookie", res.cookie),
            ("notary_token", res.notary_token),
        ):
            if new_val and acc.get(field) != new_val:
                acc[field] = new_val
                changed = True
        return changed
    if is_enabled_in_cfg:
        acc["enabled"] = False
        changed = True
    if is_enabled_in_cfg or res.account_id in auto_disabled_ids:
        next_auto_disabled.add(res.account_id)
    return changed


def _sync_gateway_config_disk(
    cfg_path: Path,
    cfg_data: dict[str, Any],
    accounts: list[dict[str, Any]],
    results: list[AccountCheckResult],
    auto_disabled_ids: set[str],
    primary: AccountCheckResult | None,
    force_write: bool = False,
) -> tuple[bool, set[str]]:
    """Fallback disk sync when gateway HTTP auth credentials are unavailable in .env."""
    next_auto_disabled = set(auto_disabled_ids)
    changed = force_write
    cfg_data["museai_accounts"] = accounts
    for acc, res in zip(accounts, results):
        if _apply_disk_result_to_account(acc, res, auto_disabled_ids, next_auto_disabled):
            changed = True
    if primary is not None:
        src_acc = next((a for a in accounts if str(a.get("id")) == primary.account_id), {})
        for top_key, val in (
            ("museai_vm_id", primary.vm_id),
            ("museai_ws_url", primary.ws_url or str(src_acc.get("ws_url") or "")),
            ("museai_cookie", primary.cookie or str(src_acc.get("cookie") or "")),
            ("museai_notary_token", primary.notary_token or str(src_acc.get("notary_token") or "")),
        ):
            if val and cfg_data.get(top_key) != val:
                cfg_data[top_key] = val
                changed = True
    if changed:
        _write_text_atomic_0600(cfg_path, json.dumps(cfg_data, indent=2) + "\n")
    return changed, next_auto_disabled


def _resolve_api_bearer_headers(env: dict[str, str]) -> dict[str, str]:
    key = next(
        (
            str(env.get(k) or "").strip().strip('"').strip("'")
            for k in ("GW_API_KEY", "GATEWAY_API_KEY", "API_KEY", "OPENAI_API_KEY")
            if str(env.get(k) or "").strip()
        ),
        "",
    )
    headers = {"Content-Type": "application/json", "Accept": "application/json"}
    if key:
        headers["Authorization"] = f"Bearer {key}"
    return headers


def _delete_standalone_account_ids(base_url: str, headers: dict[str, str], ids_to_remove: set[str]) -> None:
    for eid in sorted(ids_to_remove):
        if not eid:
            continue
        req = urllib.request.Request(
            f"{base_url}/custom/muse-ai/accounts/{eid}",
            headers=headers,
            method="DELETE",
        )
        try:
            with urllib.request.urlopen(req, timeout=8.0):
                pass
        except urllib.error.HTTPError as exc:
            if exc.code != 404:
                print(f"[warn] standalone account delete {eid} returned {exc.code}", file=sys.stderr)
        except Exception:
            pass


def _sync_standalone_muse_pool(
    gateway_url: str,
    env: dict[str, str],
    accounts: list[dict[str, Any]],
    evicted_ids: list[str] | None = None,
) -> bool:
    """Keep standalone /custom/muse-ai SQLite & in-memory MuseAccountPool synced with studio pool."""
    if os.environ.get("PYTEST_CURRENT_TEST") or "unittest" in sys.modules or "pytest" in sys.modules:
        return False
    if not gateway_url or not accounts:
        return False
    base = gateway_url.rstrip("/")
    headers = _resolve_api_bearer_headers(env)
    valid_ids = {str(a.get("id") or "").strip() for a in accounts if str(a.get("id") or "").strip()}
    remove_set = {str(i).strip() for i in (evicted_ids or []) if str(i).strip()}
    try:
        get_req = urllib.request.Request(f"{base}/custom/muse-ai/accounts", headers=headers, method="GET")
        with urllib.request.urlopen(get_req, timeout=8.0) as gresp:
            body = json.loads(gresp.read().decode("utf-8"))
            for item in body.get("accounts") or []:
                if isinstance(item, dict):
                    rid = str(item.get("id") or "").strip()
                    if rid and rid not in valid_ids:
                        remove_set.add(rid)
    except Exception:
        pass
    if remove_set:
        _delete_standalone_account_ids(base, headers, remove_set)
    try:
        req = urllib.request.Request(
            f"{base}/custom/muse-ai/accounts",
            data=json.dumps({"accounts": accounts}).encode("utf-8"),
            headers=headers,
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=10.0) as resp:
            return resp.status == 200
    except Exception as exc:
        print(f"[warn] standalone /custom/muse-ai pool sync skipped: {exc}", file=sys.stderr)
        return False


def _clear_stale_gateway_db_muse_accounts(db_path: Path, valid_ids: set[str] | None = None) -> None:
    """Delete stale muse rows from gateway.db so restart hydrates strictly from clean 1B/2B pool."""
    if not db_path.is_file():
        return
    try:
        with closing(sqlite3.connect(db_path.resolve(), timeout=5.0)) as conn:
            conn.execute("DELETE FROM accounts WHERE provider = 'muse'")
            has_mod_table = conn.execute(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='mod_muse_ai__account'"
            ).fetchone()
            if has_mod_table and valid_ids is not None:
                if valid_ids:
                    placeholders = ",".join("?" for _ in valid_ids)
                    conn.execute(
                        f"DELETE FROM mod_muse_ai__account WHERE id NOT IN ({placeholders})",
                        tuple(sorted(valid_ids)),
                    )
                else:
                    conn.execute("DELETE FROM mod_muse_ai__account")
            conn.commit()
    except (sqlite3.Error, OSError) as exc:
        print(f"[warn] failed clearing stale muse rows in gateway.db: {exc}", file=sys.stderr)


def _maybe_notify_low_studio_pool(
    *,
    active_cnt: int,
    total_cnt: int,
    results: list[AccountCheckResult],
    last_alert_ts: float,
    cooldown_secs: float = 3600.0,
) -> float:
    """Send Telegram alert to Admin group when active Studio Muse accounts <= 1 (60m cooldown)."""
    if os.environ.get("PYTEST_CURRENT_TEST") or "unittest" in sys.modules or "pytest" in sys.modules:
        return last_alert_ts
    now_ts = datetime.now(timezone.utc).timestamp()
    if last_alert_ts > 0 and (now_ts - last_alert_ts) < cooldown_secs:
        return last_alert_ts
    shopbot_env = Path("/home/ubuntu/projects/tg-shop-workflow/.env")
    if not shopbot_env.exists():
        return last_alert_ts
    senv = parse_env_file(shopbot_env)
    bot_token = (senv.get("BOT_TOKEN") or "").strip()
    admin_chat = (senv.get("ADMIN_GROUP_ID") or "").strip()
    if not bot_token or not admin_chat:
        return last_alert_ts
    lines = [
        f"⚠️ <b>CẢNH BÁO POOL MUSE STUDIO THẤP ({active_cnt}/{total_cnt} sống)</b>",
        "Một số tài khoản Muse AI Studio đã hết hạn/mất VM và không tự reload được:",
    ]
    for r in results:
        icon = "✅" if r.active else "❌"
        lines.append(f"{icon} {r.label} ({r.account_id}): {r.reason}")
    payload = json.dumps({"chat_id": admin_chat, "text": "\n".join(lines), "parse_mode": "HTML"}).encode("utf-8")
    try:
        req = urllib.request.Request(
            f"https://api.telegram.org/bot{bot_token}/sendMessage",
            data=payload,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=10.0):
            return now_ts
    except Exception as exc:
        print(f"[warn] low-pool Telegram alert failed: {exc}", file=sys.stderr)
        return last_alert_ts


def _normalize_muse_proxy_tags(cfg_data: dict[str, Any], accounts: list[dict[str, Any]]) -> None:
    top_proxy = cfg_data.get("museai_proxy_url")
    if (
        isinstance(top_proxy, str)
        and "residential~" in top_proxy
        and "~unmetered:" in top_proxy
        and "~muse~unmetered:" not in top_proxy
    ):
        cfg_data["museai_proxy_url"] = top_proxy.replace("~unmetered:", "~muse~unmetered:", 1)
    for acc in accounts:
        pu = acc.get("proxy_url")
        if isinstance(pu, str) and "residential~" in pu and "~unmetered:" in pu and "~muse~unmetered:" not in pu:
            acc["proxy_url"] = pu.replace("~unmetered:", "~muse~unmetered:", 1)


def _load_cron_state(cron_state_path: Path) -> tuple[str | None, set[str], float]:
    if not cron_state_path.exists():
        return None, set(), 0.0
    try:
        prev = json.loads(cron_state_path.read_text(encoding="utf-8"))
        prev_id = str(prev.get("primary_account_id") or "").strip() or None
        auto_dis = {str(item).strip() for item in (prev.get("auto_disabled_ids") or []) if str(item).strip()}
        last_ts = float(prev.get("last_low_pool_alert_ts") or 0.0)
        return prev_id, auto_dis, last_ts
    except (ValueError, TypeError):
        return None, set(), 0.0


def run_cycle(
    *,
    gateway_dir: Path,
    gateway_url: str | None = None,
    rpc_url: str = "http://127.0.0.1:8787",
    rpc_env_file: Path | None = None,
    muse_reg_dir: Path | None = None,
    on_switch_cmd: str = "",
    dry_run: bool = False,
    target_active: int = 3,
    max_add_per_run: int = 2,
) -> dict[str, Any]:
    env_path = gateway_dir / ".env"
    cfg_path = gateway_dir / "gateway_config.json"
    env = parse_env_file(env_path)

    state_dir_rel = env.get("GW_STATE_DIR", ".gw_state")
    state_dir = Path(state_dir_rel) if Path(state_dir_rel).is_absolute() else (gateway_dir / state_dir_rel)
    cron_state_path = state_dir / "muse_vm_cron_state.json"
    resolved_gw_url = _resolve_gateway_url(gateway_url, env)
    rpc_key = parse_env_file(rpc_env_file).get("MUSE_RPC_API_KEY", "") if rpc_env_file else ""

    if not cfg_path.exists():
        raise FileNotFoundError(f"Missing gateway_config.json at {cfg_path}")
    cfg_data = json.loads(cfg_path.read_text(encoding="utf-8"))
    raw_accounts = cfg_data.get("museai_accounts") or []
    if isinstance(raw_accounts, str):
        try:
            raw_accounts = json.loads(raw_accounts)
            cfg_data["museai_accounts"] = raw_accounts
        except ValueError:
            raw_accounts = []
    accounts = [a for a in raw_accounts if isinstance(a, dict)]
    _normalize_muse_proxy_tags(cfg_data, accounts)
    fallback_proxies = load_us_proxies_from_db(state_dir / "gateway.db")
    prev_primary_id, auto_disabled_ids, last_low_pool_alert_ts = _load_cron_state(cron_state_path)

    evicted_ids: list[str] = []
    if not dry_run and muse_reg_dir is not None:
        accounts, evicted_ids, _ = evict_ineligible_studio_accounts(accounts, muse_reg_dir=muse_reg_dir)
        if evicted_ids:
            auto_disabled_ids.difference_update(evicted_ids)
            cfg_data["museai_accounts"] = accounts

    def _verify_one(acc: dict[str, Any]) -> AccountCheckResult:
        return verify_account_status(
            acc,
            fallback_proxies=fallback_proxies,
            rpc_url=rpc_url,
            rpc_key=rpc_key,
            muse_reg_dir=muse_reg_dir,
        )

    if len(accounts) <= 1:
        results = [_verify_one(acc) for acc in accounts]
    else:
        with ThreadPoolExecutor(max_workers=min(8, len(accounts)), thread_name_prefix="muse-vm-chk") as pool:
            results = list(pool.map(_verify_one, accounts))

    selectable_results = [
        res
        for acc, res in zip(accounts, results)
        if acc.get("enabled", True) is not False or res.account_id in auto_disabled_ids
    ]
    primary, switched = select_primary_active_account(selectable_results, prev_primary_id)

    api_synced = False
    disk_changed = bool(evicted_ids)
    next_auto_disabled = set(auto_disabled_ids)
    if not dry_run:
        replenish_threshold = 1 if target_active <= 3 else max(1, target_active - 1)
        if sum(1 for r in results if r.active) <= replenish_threshold:
            replenished = replenish_old_1b_2b_studio_pool(
                cfg_data=cfg_data,
                accounts=accounts,
                results=results,
                muse_reg_dir=muse_reg_dir,
                fallback_proxies=fallback_proxies,
                state_dir=state_dir,
                target_active=target_active,
                max_add_per_run=max_add_per_run,
                min_active=replenish_threshold,
                verify_fn=verify_account_status,
            )
            if replenished:
                cfg_data["museai_accounts"] = accounts
                _write_text_atomic_0600(cfg_path, json.dumps(cfg_data, indent=2) + "\n")
                selectable_results = [
                    res
                    for acc, res in zip(accounts, results)
                    if acc.get("enabled", True) is not False or res.account_id in auto_disabled_ids
                ]
                primary, switched = select_primary_active_account(selectable_results, prev_primary_id)
                disk_changed = True

        valid_ids = {str(a.get("id") or "").strip() for a in accounts if str(a.get("id") or "").strip()}
        if disk_changed:
            _clear_stale_gateway_db_muse_accounts(state_dir / "gateway.db", valid_ids=valid_ids)

        api_synced, next_auto_disabled = _sync_gateway_pool(
            resolved_gw_url, env, accounts, results, auto_disabled_ids, evicted_ids=evicted_ids
        )
        if not api_synced:
            d_chg, next_auto_disabled = _sync_gateway_config_disk(
                cfg_path,
                cfg_data,
                accounts,
                results,
                auto_disabled_ids,
                primary,
                force_write=disk_changed,
            )
            if d_chg:
                disk_changed = True
            if disk_changed:
                _clear_stale_gateway_db_muse_accounts(state_dir / "gateway.db", valid_ids=valid_ids)

        if primary is not None:
            src_acc = next((a for a in accounts if str(a.get("id")) == primary.account_id), {})
            env_updates = {
                "GW_MUSEAI_VM_ID": primary.vm_id,
                "GW_MUSEAI_WS_URL": primary.ws_url or str(src_acc.get("ws_url") or ""),
            }
            eff_cookie = primary.cookie or str(src_acc.get("cookie") or "")
            if eff_cookie:
                env_updates["GW_MUSEAI_COOKIE"] = eff_cookie
            if primary.notary_token:
                env_updates["GW_MUSEAI_NOTARY_TOKEN"] = primary.notary_token
            update_env_file_atomic(env_path, env_updates)

        if not api_synced and on_switch_cmd.strip() and (switched or disk_changed):
            try:
                subprocess.run(shlex.split(on_switch_cmd), check=False, timeout=30)
                time.sleep(1.5)
            except Exception as exc:
                print(f"[warn] on-switch-cmd failed: {exc}", file=sys.stderr)

        _sync_standalone_muse_pool(resolved_gw_url, env, accounts, evicted_ids=evicted_ids)

        active_cnt = sum(1 for r in results if r.active)
        is_prod_gw = gateway_dir.resolve() == Path("/home/ubuntu/toolcase-gateway").resolve()
        if is_prod_gw:
            from muse_studio_recycler import reconcile_recycled_1b_returns

            reconcile_recycled_1b_returns(
                shop_db=Path("/home/ubuntu/projects/tg-shop-workflow/data/shop.db"),
                state_dir=state_dir,
            )
        if active_cnt <= 1 and is_prod_gw:
            last_low_pool_alert_ts = _maybe_notify_low_studio_pool(
                active_cnt=active_cnt,
                total_cnt=len(results),
                results=results,
                last_alert_ts=last_low_pool_alert_ts,
            )

        state_dir.mkdir(parents=True, exist_ok=True)
        cron_state_path.write_text(
            json.dumps(
                {
                    "updated_at": datetime.now(timezone.utc).isoformat(),
                    "primary_account_id": primary.account_id if primary else "",
                    "primary_label": primary.label if primary else "",
                    "gw_museai_vm_id": primary.vm_id if primary else "",
                    "switched": switched,
                    "evicted_ids": evicted_ids,
                    "last_low_pool_alert_ts": last_low_pool_alert_ts,
                    "auto_disabled_ids": sorted(next_auto_disabled),
                    "accounts": [
                        {
                            "id": r.account_id,
                            "label": r.label,
                            "active": r.active,
                            "vm_id": r.vm_id,
                            "reason": r.reason,
                            "reloaded_cookie": r.reloaded_cookie,
                        }
                        for r in results
                    ],
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )

    return {
        "ok": primary is not None,
        "dry_run": dry_run,
        "api_synced": api_synced,
        "switched": switched,
        "evicted_ids": evicted_ids,
        "previous_primary_id": prev_primary_id,
        "primary_account_id": primary.account_id if primary else None,
        "primary_label": primary.label if primary else None,
        "GW_MUSEAI_VM_ID": primary.vm_id if primary else None,
        "active_count": sum(1 for r in results if r.active),
        "total_count": len(results),
        "accounts": [
            {
                "id": r.account_id,
                "label": r.label,
                "active": r.active,
                "vm_id": r.vm_id,
                "ws_url": r.ws_url,
                "reason": r.reason,
                "reloaded_cookie": r.reloaded_cookie,
            }
            for r in results
        ],
    }


def main() -> int:
    default_gw_dir = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(
        description="Verify Muse AI accounts, retrieve GW_MUSEAI_VM_ID, and maintain funded old 1B/2B Studio pool."
    )
    parser.add_argument("--gateway-dir", type=Path, default=default_gw_dir)
    parser.add_argument("--gateway-url", default="")
    parser.add_argument("--rpc-url", default="http://127.0.0.1:8787")
    parser.add_argument(
        "--rpc-env-file",
        type=Path,
        default=Path("/home/ubuntu/projects/automatic-register-muse/.env.rpc"),
    )
    parser.add_argument(
        "--muse-reg-dir",
        type=Path,
        default=Path("/home/ubuntu/projects/automatic-register-muse"),
    )
    parser.add_argument(
        "--on-switch-cmd",
        default="",
        help="Optional command to reload gateway when API auth is unavailable and account status/primary switched.",
    )
    parser.add_argument(
        "--target-active",
        type=int,
        default=int(os.environ.get("MUSE_VM_TARGET_ACTIVE", "3") or "3"),
        help="Desired minimum number of active Muse AI 1B/2B accounts to maintain in Studio pool (default: 3).",
    )
    parser.add_argument(
        "--max-add-per-run",
        type=int,
        default=int(os.environ.get("MUSE_VM_MAX_ADD_PER_RUN", "2") or "2"),
        help="Maximum new old 1B/2B accounts to pull from muse_state.db per cron run (default: 2).",
    )
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()

    summary = run_cycle(
        gateway_dir=args.gateway_dir,
        gateway_url=args.gateway_url or None,
        rpc_url=args.rpc_url,
        rpc_env_file=args.rpc_env_file if args.rpc_env_file.exists() else None,
        muse_reg_dir=args.muse_reg_dir if args.muse_reg_dir.exists() else None,
        on_switch_cmd=args.on_switch_cmd,
        dry_run=args.dry_run,
        target_active=max(1, int(args.target_active)),
        max_add_per_run=max(1, int(args.max_add_per_run)),
    )
    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        print(
            f"[{datetime.now(timezone.utc).isoformat()}] active={summary['active_count']}/{summary['total_count']} "
            f"primary={summary['primary_label']} GW_MUSEAI_VM_ID={summary['GW_MUSEAI_VM_ID']} "
            f"switched={summary['switched']} api_synced={summary['api_synced']}"
        )
        for acc in summary["accounts"]:
            print(
                f"  - {acc['label']} ({acc['id']}): active={acc['active']} "
                f"vm_id={acc['vm_id'] or '-'} reason={acc['reason']}"
            )
    return 0 if summary["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
