"""Gateway dashboard API, disk config, standalone module pool, and SQLite sync helpers for Muse VM cron."""

from __future__ import annotations

from contextlib import closing
from datetime import datetime, timezone
import http.client
import http.cookiejar
import json
import os
from pathlib import Path
import re
import sqlite3
import sys
import tempfile
from typing import Any, Callable
import urllib.request

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

from muse_studio_recycler import begin_immediate, open_wal_sqlite  # noqa: E402
from muse_vm_checker import AccountCheckResult  # noqa: E402

_MIME_JSON = "application/json"
_SAFE_ACCOUNT_ID_RE = re.compile(r"^[A-Za-z0-9_-]{1,64}$")


def write_text_atomic_0600(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", dir=str(path.parent))
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(content)
            fh.flush()
            os.fsync(fh.fileno())
        os.chmod(tmp_name, 0o600)
        os.replace(tmp_name, path)
    finally:
        if os.path.exists(tmp_name):
            try:
                os.unlink(tmp_name)
            except OSError:
                pass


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
            headers={"Accept": _MIME_JSON},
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
            headers={"Content-Type": _MIME_JSON},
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


def sync_gateway_pool(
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


def _update_top_level_primary_cfg(
    cfg_data: dict[str, Any],
    accounts: list[dict[str, Any]],
    primary: AccountCheckResult | None,
) -> bool:
    if primary is None:
        return False
    changed = False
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
    return changed


def sync_gateway_config_disk(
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
    if _update_top_level_primary_cfg(cfg_data, accounts, primary):
        changed = True
    if changed:
        write_text_atomic_0600(cfg_path, json.dumps(cfg_data, indent=2) + "\n")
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
    headers = {"Content-Type": _MIME_JSON, "Accept": _MIME_JSON}
    if key:
        headers["Authorization"] = f"Bearer {key}"
    return headers


def _resolve_local_gateway_port(env: dict[str, str]) -> int:
    raw_port = (env.get("GW_LISTEN_PORT") or "28130").strip()
    try:
        port = int(raw_port)
    except ValueError:
        return 28130
    return port if 1 <= port <= 65535 else 28130


def _local_standalone_request(
    port: int,
    method: str,
    path: str,
    headers: dict[str, str],
    body: bytes | None = None,
) -> tuple[int, str]:
    with closing(http.client.HTTPConnection("127.0.0.1", port, timeout=10.0)) as conn:
        conn.request(method, path, body=body, headers=headers)
        resp = conn.getresponse()
        return resp.status, resp.read().decode("utf-8", errors="replace")


def _collect_stale_standalone_ids(
    port: int,
    headers: dict[str, str],
    valid_ids: set[str],
    evicted_ids: list[str] | None,
) -> set[str]:
    remove_set = {
        clean
        for raw_id in (evicted_ids or [])
        if (clean := str(raw_id).strip()) and _SAFE_ACCOUNT_ID_RE.fullmatch(clean)
    }
    try:
        status, raw_body = _local_standalone_request(port, "GET", "/custom/muse-ai/accounts", headers)
        if status != 200:
            return remove_set
        for item in json.loads(raw_body).get("accounts") or []:
            if not isinstance(item, dict):
                continue
            rid = str(item.get("id") or "").strip()
            if rid and rid not in valid_ids and _SAFE_ACCOUNT_ID_RE.fullmatch(rid):
                remove_set.add(rid)
    except Exception:
        pass
    return remove_set


def sync_standalone_muse_pool(
    env: dict[str, str],
    accounts: list[dict[str, Any]],
    evicted_ids: list[str] | None = None,
) -> bool:
    """Keep local loopback /custom/muse-ai SQLite & in-memory MuseAccountPool synced with studio pool."""
    if os.environ.get("PYTEST_CURRENT_TEST") or "unittest" in sys.modules or "pytest" in sys.modules:
        return False
    if not accounts:
        return False
    port = _resolve_local_gateway_port(env)
    headers = _resolve_api_bearer_headers(env)
    valid_ids = {str(a.get("id") or "").strip() for a in accounts if str(a.get("id") or "").strip()}
    for eid in sorted(_collect_stale_standalone_ids(port, headers, valid_ids, evicted_ids)):
        try:
            st, _ = _local_standalone_request(port, "DELETE", f"/custom/muse-ai/accounts/{eid}", headers)
            if st not in (200, 404):
                print(f"[warn] standalone account delete {eid} returned {st}", file=sys.stderr)
        except Exception:
            pass
    try:
        st, _ = _local_standalone_request(
            port,
            "POST",
            "/custom/muse-ai/accounts",
            headers,
            body=json.dumps({"accounts": accounts}).encode("utf-8"),
        )
        return st == 200
    except Exception as exc:
        print(f"[warn] standalone /custom/muse-ai pool sync skipped: {exc}", file=sys.stderr)
        return False


def clear_stale_gateway_db_muse_accounts(db_path: Path, valid_ids: set[str] | None = None) -> None:
    """Delete stale muse rows from gateway.db so restart hydrates strictly from clean 1B/2B pool."""
    if not db_path.is_file():
        return
    try:
        with open_wal_sqlite(db_path) as conn, begin_immediate(conn):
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
    except (sqlite3.Error, OSError) as exc:
        print(f"[warn] failed clearing stale muse rows in gateway.db: {exc}", file=sys.stderr)


def maybe_notify_low_studio_pool(
    *,
    active_cnt: int,
    total_cnt: int,
    results: list[AccountCheckResult],
    last_alert_ts: float,
    parse_env_fn: Callable[[Path], dict[str, str]],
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
    senv = parse_env_fn(shopbot_env)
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
            headers={"Content-Type": _MIME_JSON},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=10.0) as resp:
            _ = resp.status
        return now_ts
    except Exception as exc:
        print(f"[warn] low-pool Telegram alert failed: {exc}", file=sys.stderr)
        return last_alert_ts
