#!/usr/bin/env python3
"""Cronjob orchestrator: verifies Muse AI accounts, updates GW_MUSEAI_VM_ID,
evicts SOLD/ordered shop.db accounts & blank 0B accounts, replenishes only
funded old 1B/2B accounts locked under 9999-12-29T23:59:59, flags permanently
dead saved cookies in muse_state.db, and syncs active/inactive states with
Toolcase Gateway without interrupting active in-flight video/image renders.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from dataclasses import dataclass
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import shlex
import sqlite3
import subprocess
import sys
import time
from typing import Any

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

from muse_gateway_sync import (  # noqa: E402
    GatewayApiClient,
    clear_stale_gateway_db_muse_accounts as _clear_stale_gateway_db_muse_accounts,
    count_inflight_media_jobs as _count_inflight_media_jobs,
    maybe_notify_low_studio_pool,
    sync_gateway_config_disk as _sync_gateway_config_disk,
    sync_gateway_pool as _sync_gateway_pool,
    sync_standalone_muse_pool as _sync_standalone_muse_pool,
    write_text_atomic_0600 as _write_text_atomic_0600,
)
import muse_studio_pool_filter as _pool_filter  # noqa: E402
from muse_studio_pool_filter import (  # noqa: E402
    evict_ineligible_studio_accounts,
    reconcile_dead_pool_cookies_in_state_db,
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
    "reconcile_dead_pool_cookies_in_state_db",
    "replenish_old_1b_2b_studio_pool",
    "run_cycle",
    "select_primary_active_account",
    "update_env_file_atomic",
    "verify_account_status",
]

_GATEWAY_DB_NAME = "gateway.db"
_UNMETERED_TAG = "~unmetered:"
_MUSE_UNMETERED_TAG = "~muse~unmetered:"
_LOOPBACK_HTTP_SCHEME = "http"
_BLOCKED_DIRECT_FALLBACK_HOSTS = (
    "surfshark.",
    "totallyacdn.",
    "windscribe.",
    "bifrostnetwork.",
    "oxylabs.",
    "brightdata.",
    "dataimpulse.",
    "smartproxy.",
    "iproyal.",
    "evomi.",
)


@dataclass
class _CyclePaths:
    gateway_dir: Path
    cfg_path: Path
    env_path: Path
    state_dir: Path
    gateway_db_path: Path
    cron_state_path: Path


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


def _normalize_fallback_proxy_url(url: str) -> str | None:
    ul = url.lower()
    if any(host in ul for host in _BLOCKED_DIRECT_FALLBACK_HOSTS):
        return None
    if ul.startswith(("socks5://127.0.0.1:279", "socks5h://127.0.0.1:279")):
        url = f"{_LOOPBACK_HTTP_SCHEME}://" + url.split("://", 1)[1]
    return url if url.lower().startswith(("http://", "https://")) else None


def load_us_proxies_from_db(db_path: Path) -> list[str]:
    try:
        resolved_path = db_path.resolve()
    except OSError:
        return []
    if not resolved_path.is_file():
        return []
    proxies: list[str] = []
    try:
        with closing(sqlite3.connect(resolved_path, timeout=5.0)) as conn:
            conn.execute("PRAGMA busy_timeout = 5000")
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
    normalized = [norm for u in proxies if (norm := _normalize_fallback_proxy_url(u)) is not None]
    return normalized[:4]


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


def _rewrite_muse_unmetered_proxy(url_val: Any) -> str | None:
    if (
        isinstance(url_val, str)
        and ("residential~" in url_val or "bridge_resi~" in url_val)
        and _UNMETERED_TAG in url_val
        and _MUSE_UNMETERED_TAG not in url_val
    ):
        return url_val.replace(_UNMETERED_TAG, _MUSE_UNMETERED_TAG, 1)
    return None


def _normalize_muse_proxy_tags(cfg_data: dict[str, Any], accounts: list[dict[str, Any]]) -> None:
    rewritten_top = _rewrite_muse_unmetered_proxy(cfg_data.get("museai_proxy_url"))
    if rewritten_top is not None:
        cfg_data["museai_proxy_url"] = rewritten_top
    for acc in accounts:
        rewritten = _rewrite_muse_unmetered_proxy(acc.get("proxy_url"))
        if rewritten is not None:
            acc["proxy_url"] = rewritten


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


def _update_primary_env(env_path: Path, accounts: list[dict[str, Any]], primary: AccountCheckResult | None) -> None:
    if primary is None:
        return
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


def _write_cron_state_file(
    cron_state_path: Path,
    primary: AccountCheckResult | None,
    switched: bool,
    evicted_ids: list[str],
    last_low_pool_alert_ts: float,
    next_auto_disabled: set[str],
    results: list[AccountCheckResult],
) -> None:
    cron_state_path.parent.mkdir(parents=True, exist_ok=True)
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


def _run_prod_housekeeping(
    gateway_dir: Path,
    state_dir: Path,
    results: list[AccountCheckResult],
    last_low_pool_alert_ts: float,
) -> float:
    is_prod_gw = gateway_dir.resolve() == Path("/home/ubuntu/toolcase-gateway").resolve()
    if not is_prod_gw:
        return last_low_pool_alert_ts
    from muse_studio_recycler import reconcile_recycled_1b_returns

    reconcile_recycled_1b_returns(
        shop_db=_pool_filter.DEFAULT_SHOP_DB_PATH,
        state_dir=state_dir,
    )
    active_cnt = sum(1 for r in results if r.active)
    if active_cnt <= 1:
        return maybe_notify_low_studio_pool(
            active_cnt=active_cnt,
            total_cnt=len(results),
            results=results,
            last_alert_ts=last_low_pool_alert_ts,
            parse_env_fn=parse_env_file,
        )
    return last_low_pool_alert_ts


def _parse_accounts_from_cfg(cfg_data: dict[str, Any]) -> list[dict[str, Any]]:
    raw_accounts = cfg_data.get("museai_accounts") or []
    if isinstance(raw_accounts, str):
        try:
            raw_accounts = json.loads(raw_accounts)
            cfg_data["museai_accounts"] = raw_accounts
        except ValueError:
            raw_accounts = []
    return [a for a in raw_accounts if isinstance(a, dict)]


def _verify_accounts_concurrently(
    accounts: list[dict[str, Any]],
    fallback_proxies: list[str],
    rpc_url: str,
    rpc_key: str,
    muse_reg_dir: Path | None,
) -> list[AccountCheckResult]:
    def _verify_one(acc: dict[str, Any]) -> AccountCheckResult:
        return verify_account_status(
            acc,
            fallback_proxies=fallback_proxies,
            rpc_url=rpc_url,
            rpc_key=rpc_key,
            muse_reg_dir=muse_reg_dir,
        )

    if len(accounts) <= 1:
        return [_verify_one(acc) for acc in accounts]
    with ThreadPoolExecutor(max_workers=min(8, len(accounts)), thread_name_prefix="muse-vm-chk") as pool:
        return list(pool.map(_verify_one, accounts))


def _select_active_primary(
    accounts: list[dict[str, Any]],
    results: list[AccountCheckResult],
    auto_disabled_ids: set[str],
    prev_primary_id: str | None,
) -> tuple[AccountCheckResult | None, bool]:
    selectable = [
        res
        for acc, res in zip(accounts, results)
        if acc.get("enabled", True) is not False or res.account_id in auto_disabled_ids
    ]
    return select_primary_active_account(selectable, prev_primary_id)


def _maybe_run_switch_cmd(
    on_switch_cmd: str,
    api_synced: bool,
    should_reload: bool,
    *,
    state_dir: Path | None = None,
) -> bool:
    if api_synced or not on_switch_cmd.strip() or not should_reload:
        return False
    if state_dir is not None:
        inflight = _count_inflight_media_jobs(state_dir)
        if inflight > 0:
            print(
                f"[info] deferring on-switch-cmd reload while {inflight} media job(s) are in-flight",
                file=sys.stderr,
            )
            return False
    try:
        subprocess.run(shlex.split(on_switch_cmd), check=False, timeout=30)
        time.sleep(1.5)
        return True
    except Exception as exc:
        print(f"[warn] on-switch-cmd failed: {exc}", file=sys.stderr)
        return False


def _replenish_if_below_target(
    *,
    cfg_path: Path,
    cfg_data: dict[str, Any],
    accounts: list[dict[str, Any]],
    results: list[AccountCheckResult],
    muse_reg_dir: Path | None,
    fallback_proxies: list[str],
    state_dir: Path,
    shop_db: Path,
    target_active: int,
    max_add_per_run: int,
) -> bool:
    threshold = 1 if target_active <= 3 else max(1, target_active - 1)
    if sum(1 for r in results if r.active) > threshold:
        return False
    replenished = replenish_old_1b_2b_studio_pool(
        cfg_data=cfg_data,
        accounts=accounts,
        results=results,
        muse_reg_dir=muse_reg_dir,
        fallback_proxies=fallback_proxies,
        state_dir=state_dir,
        target_active=target_active,
        max_add_per_run=max_add_per_run,
        min_active=threshold,
        shop_db=shop_db,
        verify_fn=verify_account_status,
    )
    if not replenished:
        return False
    cfg_data["museai_accounts"] = accounts
    _write_text_atomic_0600(cfg_path, json.dumps(cfg_data, indent=2) + "\n")
    return True


def _persist_live_cycle_updates(
    paths: _CyclePaths,
    *,
    resolved_gw_url: str,
    env: dict[str, str],
    cfg_data: dict[str, Any],
    accounts: list[dict[str, Any]],
    results: list[AccountCheckResult],
    auto_disabled_ids: set[str],
    evicted_ids: list[str],
    primary: AccountCheckResult | None,
    switched: bool,
    disk_changed: bool,
    on_switch_cmd: str,
    last_low_pool_alert_ts: float,
) -> bool:
    valid_ids = {str(a.get("id") or "").strip() for a in accounts if str(a.get("id") or "").strip()}
    if disk_changed:
        _clear_stale_gateway_db_muse_accounts(paths.gateway_db_path, valid_ids=valid_ids)

    api_synced, next_auto_disabled = _sync_gateway_pool(
        resolved_gw_url, env, accounts, results, auto_disabled_ids, evicted_ids=evicted_ids
    )
    if not api_synced:
        d_chg, next_auto_disabled = _sync_gateway_config_disk(
            paths.cfg_path, cfg_data, accounts, results, auto_disabled_ids, primary, force_write=disk_changed
        )
        disk_changed = disk_changed or d_chg
        if disk_changed:
            _clear_stale_gateway_db_muse_accounts(paths.gateway_db_path, valid_ids=valid_ids)

    _update_primary_env(paths.env_path, accounts, primary)
    _maybe_run_switch_cmd(
        on_switch_cmd,
        api_synced,
        switched or disk_changed,
        state_dir=paths.state_dir,
    )
    _sync_standalone_muse_pool(env, accounts, evicted_ids=evicted_ids)
    next_alert_ts = _run_prod_housekeeping(paths.gateway_dir, paths.state_dir, results, last_low_pool_alert_ts)
    _write_cron_state_file(
        paths.cron_state_path, primary, switched, evicted_ids, next_alert_ts, next_auto_disabled, results
    )
    return api_synced


def run_cycle(
    *,
    gateway_dir: Path,
    gateway_url: str | None = None,
    rpc_url: str = "http://127.0.0.1:8787",
    rpc_env_file: Path | None = None,
    muse_reg_dir: Path | None = None,
    shop_db: Path | None = None,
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
    paths = _CyclePaths(
        gateway_dir=gateway_dir,
        cfg_path=cfg_path,
        env_path=env_path,
        state_dir=state_dir,
        gateway_db_path=state_dir / _GATEWAY_DB_NAME,
        cron_state_path=state_dir / "muse_vm_cron_state.json",
    )
    resolved_gw_url = _resolve_gateway_url(gateway_url, env)
    rpc_key = parse_env_file(rpc_env_file).get("MUSE_RPC_API_KEY", "") if rpc_env_file else ""
    eff_shop_db = shop_db if shop_db is not None else _pool_filter.DEFAULT_SHOP_DB_PATH

    if not cfg_path.exists():
        raise FileNotFoundError(f"Missing gateway_config.json at {cfg_path}")
    cfg_data = json.loads(cfg_path.read_text(encoding="utf-8"))
    accounts = _parse_accounts_from_cfg(cfg_data)
    _normalize_muse_proxy_tags(cfg_data, accounts)
    fallback_proxies = load_us_proxies_from_db(paths.gateway_db_path)
    prev_primary_id, auto_disabled_ids, last_low_pool_alert_ts = _load_cron_state(paths.cron_state_path)

    evicted_ids: list[str] = []
    if not dry_run:
        accounts, evicted_ids, _ = evict_ineligible_studio_accounts(
            accounts,
            muse_reg_dir=muse_reg_dir,
            shop_db=eff_shop_db,
            state_dir=state_dir,
        )
        if evicted_ids:
            auto_disabled_ids.difference_update(evicted_ids)
            cfg_data["museai_accounts"] = accounts

    results = _verify_accounts_concurrently(accounts, fallback_proxies, rpc_url, rpc_key, muse_reg_dir)
    primary, switched = _select_active_primary(accounts, results, auto_disabled_ids, prev_primary_id)

    api_synced = False
    if not dry_run:
        reconcile_dead_pool_cookies_in_state_db(results, muse_reg_dir=muse_reg_dir)
        added_any = _replenish_if_below_target(
            cfg_path=cfg_path,
            cfg_data=cfg_data,
            accounts=accounts,
            results=results,
            muse_reg_dir=muse_reg_dir,
            fallback_proxies=fallback_proxies,
            state_dir=state_dir,
            shop_db=eff_shop_db,
            target_active=target_active,
            max_add_per_run=max_add_per_run,
        )
        if added_any:
            primary, switched = _select_active_primary(accounts, results, auto_disabled_ids, prev_primary_id)
        api_synced = _persist_live_cycle_updates(
            paths,
            resolved_gw_url=resolved_gw_url,
            env=env,
            cfg_data=cfg_data,
            accounts=accounts,
            results=results,
            auto_disabled_ids=auto_disabled_ids,
            evicted_ids=evicted_ids,
            primary=primary,
            switched=switched,
            disk_changed=bool(evicted_ids) or added_any,
            on_switch_cmd=on_switch_cmd,
            last_low_pool_alert_ts=last_low_pool_alert_ts,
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
