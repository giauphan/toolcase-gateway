#!/usr/bin/env python3
"""Cronjob orchestrator: verifies Muse AI accounts, updates GW_MUSEAI_VM_ID,
and syncs active/inactive states with Toolcase Gateway.
"""

from __future__ import annotations

import argparse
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
from typing import Any
import urllib.request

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
    "extract_vm_and_ws_from_session",
    "inspect_muse_ssr_html",
    "is_valid_vm_id",
    "load_us_proxies_from_db",
    "parse_env_file",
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
                "ORDER BY failure_count ASC, success_count DESC LIMIT 10"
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
    return proxies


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


def _sync_gateway_pool(
    gateway_url: str,
    env: dict[str, str],
    accounts: list[dict[str, Any]],
    results: list[AccountCheckResult],
    auto_disabled_ids: set[str],
) -> tuple[bool, set[str]]:
    next_auto_disabled = set(auto_disabled_ids)
    try:
        username = (env.get("GW_UI_USERNAME") or os.environ.get("GW_UI_USERNAME") or "admin").strip()
        password = (env.get("GW_UI_PASSWORD") or os.environ.get("GW_UI_PASSWORD") or "").strip()
        client = GatewayApiClient(gateway_url, username, password)
        if not password and client.auth_required():
            # Dashboard UI auth is enabled and no UI password is configured in .env/env;
            # skip unauthenticated dashboard POSTs cleanly and let disk/.env sync handle state.
            return False, next_auto_disabled
        client.login()
        for acc, res in zip(accounts, results):
            is_enabled_in_cfg = acc.get("enabled", True) is not False
            if res.active:
                if not is_enabled_in_cfg and res.account_id not in auto_disabled_ids:
                    # Operator explicitly disabled this account; never re-enable it.
                    continue
                upd: dict[str, Any] = {
                    "id": res.account_id,
                    "vm_id": res.vm_id,
                    "ws_url": res.ws_url,
                }
                if res.account_id in auto_disabled_ids:
                    upd["enabled"] = True
                    next_auto_disabled.discard(res.account_id)
                if res.cookie:
                    upd["cookie"] = res.cookie
                if res.notary_token:
                    upd["notary_token"] = res.notary_token
                client.post_json("/api/v1/dashboard/muse/accounts/update", upd)
            else:
                if is_enabled_in_cfg or res.account_id in auto_disabled_ids:
                    if is_enabled_in_cfg:
                        client.post_json(
                            "/api/v1/dashboard/muse/accounts/toggle",
                            {"id": res.account_id, "enabled": False},
                        )
                    next_auto_disabled.add(res.account_id)
        return True, next_auto_disabled
    except Exception as exc:
        print(f"[warn] gateway API sync failed (falling back to disk config/.env sync): {exc}", file=sys.stderr)
        return False, next_auto_disabled


def _sync_gateway_config_disk(
    cfg_path: Path,
    cfg_data: dict[str, Any],
    accounts: list[dict[str, Any]],
    results: list[AccountCheckResult],
    auto_disabled_ids: set[str],
    primary: AccountCheckResult | None,
) -> tuple[bool, set[str]]:
    """Fallback disk sync when gateway HTTP auth credentials are unavailable in .env."""
    next_auto_disabled = set(auto_disabled_ids)
    changed = False
    for acc, res in zip(accounts, results):
        is_enabled_in_cfg = acc.get("enabled", True) is not False
        if res.active:
            if not is_enabled_in_cfg and res.account_id not in auto_disabled_ids:
                continue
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
        else:
            if is_enabled_in_cfg:
                acc["enabled"] = False
                changed = True
            if is_enabled_in_cfg or res.account_id in auto_disabled_ids:
                next_auto_disabled.add(res.account_id)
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


def run_cycle(
    *,
    gateway_dir: Path,
    gateway_url: str | None = None,
    rpc_url: str = "http://127.0.0.1:8787",
    rpc_env_file: Path | None = None,
    muse_reg_dir: Path | None = None,
    on_switch_cmd: str = "",
    dry_run: bool = False,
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
    accounts = list(cfg_data.get("museai_accounts") or [])
    fallback_proxies = load_us_proxies_from_db(state_dir / "gateway.db")

    prev_primary_id: str | None = None
    auto_disabled_ids: set[str] = set()
    if cron_state_path.exists():
        try:
            prev_state = json.loads(cron_state_path.read_text(encoding="utf-8"))
            prev_primary_id = str(prev_state.get("primary_account_id") or "").strip() or None
            auto_disabled_ids = {
                str(item).strip()
                for item in (prev_state.get("auto_disabled_ids") or [])
                if str(item).strip()
            }
        except ValueError:
            prev_primary_id = None
            auto_disabled_ids = set()

    results = [
        verify_account_status(
            acc,
            fallback_proxies=fallback_proxies,
            rpc_url=rpc_url,
            rpc_key=rpc_key,
            muse_reg_dir=muse_reg_dir,
        )
        for acc in accounts
    ]
    selectable_results = [
        res
        for acc, res in zip(accounts, results)
        if acc.get("enabled", True) is not False or res.account_id in auto_disabled_ids
    ]
    primary, switched = select_primary_active_account(selectable_results, prev_primary_id)

    api_synced = False
    disk_changed = False
    next_auto_disabled = set(auto_disabled_ids)
    if not dry_run:
        api_synced, next_auto_disabled = _sync_gateway_pool(
            resolved_gw_url, env, accounts, results, auto_disabled_ids
        )
        if not api_synced:
            disk_changed, next_auto_disabled = _sync_gateway_config_disk(
                cfg_path, cfg_data, accounts, results, auto_disabled_ids, primary
            )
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
            except Exception as exc:
                print(f"[warn] on-switch-cmd failed: {exc}", file=sys.stderr)

        state_dir.mkdir(parents=True, exist_ok=True)
        cron_state_path.write_text(
            json.dumps(
                {
                    "updated_at": datetime.now(timezone.utc).isoformat(),
                    "primary_account_id": primary.account_id if primary else "",
                    "primary_label": primary.label if primary else "",
                    "gw_museai_vm_id": primary.vm_id if primary else "",
                    "switched": switched,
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
        description="Verify Muse AI accounts, retrieve GW_MUSEAI_VM_ID, and auto-switch on inactive accounts."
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
