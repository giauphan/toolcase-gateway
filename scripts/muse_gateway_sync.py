"""Gateway dashboard API, disk config, standalone module pool, in-flight job guard, and SQLite sync helpers."""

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
import time
from typing import Any, Callable
import urllib.error
import urllib.request

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

from muse_studio_recycler import begin_immediate, open_wal_sqlite  # noqa: E402
from muse_vm_checker import AccountCheckResult  # noqa: E402

_MIME_JSON = "application/json"
_SAFE_ACCOUNT_ID_RE = re.compile(r"^[A-Za-z0-9_-]{1,64}$")
_INFLIGHT_JOB_STATUSES = frozenset({"queued", "submitting", "processing", "running", "stitching"})
_BATCH_UPSERT_THRESHOLD = 40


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


def _resolve_gateway_api_key(env: dict[str, str]) -> str:
    return next(
        (
            str(env.get(k) or "").strip().strip('"').strip("'")
            for k in ("GW_API_KEY", "GATEWAY_API_KEY", "API_KEY")
            if str(env.get(k) or "").strip()
        ),
        "",
    )


class GatewayApiClient:
    """Minimal authenticated client for Toolcase Gateway dashboard endpoints (session cookie or Bearer GW_API_KEY)."""

    def __init__(self, base_url: str, username: str, password: str, api_key: str = "") -> None:
        self.base_url = base_url.rstrip("/")
        self.username = username
        self.password = password
        self.api_key = api_key.strip()
        self.jar = http.cookiejar.CookieJar()
        self.opener = urllib.request.build_opener(
            urllib.request.ProxyHandler({}),
            urllib.request.HTTPCookieProcessor(self.jar),
        )

    def _headers(self, *, content_type: bool = False) -> dict[str, str]:
        hdrs: dict[str, str] = {"Accept": _MIME_JSON}
        if content_type:
            hdrs["Content-Type"] = _MIME_JSON
        if self.api_key:
            hdrs["Authorization"] = f"Bearer {self.api_key}"
        return hdrs

    def _open_json_with_429_retry(self, method: str, path: str, data: bytes | None = None) -> dict[str, Any]:
        for attempt in range(2):
            req = urllib.request.Request(
                f"{self.base_url}{path}",
                data=data,
                headers=self._headers(content_type=data is not None),
                method=method,
            )
            try:
                with self.opener.open(req, timeout=15.0) as resp:
                    return json.loads(resp.read().decode("utf-8"))
            except urllib.error.HTTPError as err:
                if err.code == 429 and attempt == 0:
                    raw_wait = str(err.headers.get("Retry-After") or "1.0").strip()
                    try:
                        wait_secs = min(5.0, max(0.2, float(raw_wait)))
                    except ValueError:
                        wait_secs = 1.0
                    time.sleep(wait_secs)
                    continue
                raise
        return {}

    def login(self) -> None:
        if self.password:
            self.post_json("/api/v1/auth/login", {"username": self.username, "password": self.password})

    def get_json(self, path: str) -> dict[str, Any]:
        return self._open_json_with_429_retry("GET", path)

    def auth_required(self) -> bool:
        try:
            status = self.get_json("/api/v1/auth/status")
            return bool(status.get("auth_enabled"))
        except Exception:
            return False

    def post_json(self, path: str, payload: dict[str, Any]) -> dict[str, Any]:
        body = json.dumps(payload).encode("utf-8")
        return self._open_json_with_429_retry("POST", path, data=body)


def _build_upsert_account_payload(
    acc: dict[str, Any],
    res: AccountCheckResult,
    *,
    enabled: bool,
) -> dict[str, Any]:
    merged = dict(acc)
    merged["id"] = res.account_id
    merged["label"] = res.label or str(acc.get("label") or res.account_id)
    merged["base_url"] = str(acc.get("base_url") or "https://muse.ai")
    merged["vm_id"] = res.vm_id or str(acc.get("vm_id") or "")
    merged["ws_url"] = res.ws_url or str(acc.get("ws_url") or "")
    if res.cookie:
        merged["cookie"] = res.cookie
    if res.notary_token:
        merged["notary_token"] = res.notary_token
    merged["enabled"] = enabled
    return merged


def _has_upsert_credentials(payload: dict[str, Any]) -> bool:
    return bool(str(payload.get("cookie") or "").strip() or str(payload.get("access_token") or "").strip())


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
        try:
            client.post_json("/api/v1/dashboard/muse/accounts/update", upd)
        except urllib.error.HTTPError as err:
            if err.code != 404:
                raise
            client.post_json(
                "/api/v1/dashboard/muse/accounts",
                {"accounts": [_build_upsert_account_payload(acc, res, enabled=True)]},
            )
        return
    if is_enabled_in_cfg or res.account_id in auto_disabled_ids:
        if is_enabled_in_cfg:
            try:
                client.post_json(
                    "/api/v1/dashboard/muse/accounts/toggle",
                    {"id": res.account_id, "enabled": False},
                )
            except urllib.error.HTTPError as err:
                if err.code != 404:
                    raise
        next_auto_disabled.add(res.account_id)


def _sync_large_pool_via_batch_api(
    client: GatewayApiClient,
    accounts: list[dict[str, Any]],
    results: list[AccountCheckResult],
    auto_disabled_ids: set[str],
    next_auto_disabled: set[str],
) -> None:
    batch_upserts: list[dict[str, Any]] = []
    fallback_pairs: list[tuple[dict[str, Any], AccountCheckResult]] = []
    for acc, res in zip(accounts, results):
        is_enabled_in_cfg = acc.get("enabled", True) is not False
        if res.active:
            if not is_enabled_in_cfg and res.account_id not in auto_disabled_ids:
                continue
            if res.account_id in auto_disabled_ids:
                next_auto_disabled.discard(res.account_id)
            merged = _build_upsert_account_payload(acc, res, enabled=True)
            if _has_upsert_credentials(merged):
                batch_upserts.append(merged)
            else:
                fallback_pairs.append((acc, res))
        elif is_enabled_in_cfg or res.account_id in auto_disabled_ids:
            next_auto_disabled.add(res.account_id)
            if is_enabled_in_cfg:
                merged = _build_upsert_account_payload(acc, res, enabled=False)
                if _has_upsert_credentials(merged):
                    batch_upserts.append(merged)
                else:
                    fallback_pairs.append((acc, res))
    if batch_upserts:
        client.post_json("/api/v1/dashboard/muse/accounts", {"accounts": batch_upserts})
    for acc, res in fallback_pairs:
        _sync_single_account_via_api(client, acc, res, auto_disabled_ids, next_auto_disabled)


def sync_gateway_pool(
    gateway_url: str,
    env: dict[str, str],
    accounts: list[dict[str, Any]],
    results: list[AccountCheckResult],
    auto_disabled_ids: set[str],
    evicted_ids: list[str] | None = None,
) -> tuple[bool, set[str]]:
    """Sync Studio accounts into Gateway RAM & SQLite (batch POST for >40 accounts to avoid 60-RPM 429 rate limits)."""
    next_auto_disabled = set(auto_disabled_ids)
    try:
        username = (env.get("GW_UI_USERNAME") or os.environ.get("GW_UI_USERNAME") or "admin").strip()
        password = (env.get("GW_UI_PASSWORD") or os.environ.get("GW_UI_PASSWORD") or "").strip()
        api_key = _resolve_gateway_api_key(env)
        client = GatewayApiClient(gateway_url, username, password, api_key=api_key)
        if not password and not api_key and client.auth_required():
            return False, next_auto_disabled
        if password:
            client.login()
        for eid in evicted_ids or []:
            try:
                client.post_json("/api/v1/dashboard/muse/accounts/remove", {"id": eid})
            except Exception:
                pass
        if len(accounts) > _BATCH_UPSERT_THRESHOLD:
            _sync_large_pool_via_batch_api(client, accounts, results, auto_disabled_ids, next_auto_disabled)
        else:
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
) -> tuple[bool, bool]:
    """Returns `(file_changed, structural_changed)`. Volatile `notary_token` refreshes update disk without forcing a restart."""
    file_changed = False
    structural_changed = False
    is_enabled_in_cfg = acc.get("enabled", True) is not False
    if res.active:
        if not is_enabled_in_cfg and res.account_id not in auto_disabled_ids:
            return False, False
        if res.account_id in auto_disabled_ids:
            acc["enabled"] = True
            next_auto_disabled.discard(res.account_id)
            file_changed = True
            structural_changed = True
        for field, new_val in (
            ("vm_id", res.vm_id),
            ("ws_url", res.ws_url),
            ("cookie", res.cookie),
        ):
            if new_val and acc.get(field) != new_val:
                acc[field] = new_val
                file_changed = True
                structural_changed = True
        if res.notary_token and acc.get("notary_token") != res.notary_token:
            acc["notary_token"] = res.notary_token
            file_changed = True
        return file_changed, structural_changed
    if is_enabled_in_cfg:
        acc["enabled"] = False
        file_changed = True
        structural_changed = True
    if is_enabled_in_cfg or res.account_id in auto_disabled_ids:
        next_auto_disabled.add(res.account_id)
    return file_changed, structural_changed


def _update_top_level_primary_cfg(
    cfg_data: dict[str, Any],
    accounts: list[dict[str, Any]],
    primary: AccountCheckResult | None,
) -> tuple[bool, bool]:
    if primary is None:
        return False, False
    file_changed = False
    structural_changed = False
    src_acc = next((a for a in accounts if str(a.get("id")) == primary.account_id), {})
    for top_key, val in (
        ("museai_vm_id", primary.vm_id),
        ("museai_ws_url", primary.ws_url or str(src_acc.get("ws_url") or "")),
        ("museai_cookie", primary.cookie or str(src_acc.get("cookie") or "")),
    ):
        if val and cfg_data.get(top_key) != val:
            cfg_data[top_key] = val
            file_changed = True
            structural_changed = True
    notary_val = primary.notary_token or str(src_acc.get("notary_token") or "")
    if notary_val and cfg_data.get("museai_notary_token") != notary_val:
        cfg_data["museai_notary_token"] = notary_val
        file_changed = True
    return file_changed, structural_changed


def sync_gateway_config_disk(
    cfg_path: Path,
    cfg_data: dict[str, Any],
    accounts: list[dict[str, Any]],
    results: list[AccountCheckResult],
    auto_disabled_ids: set[str],
    primary: AccountCheckResult | None,
    force_write: bool = False,
) -> tuple[bool, set[str]]:
    """Fallback disk sync when gateway HTTP auth credentials are unavailable.
    Persists volatile `notary_token` updates atomically (`0600`) while returning `structural_changed=True`
    only when account enablement, `vm_id`, `ws_url`, `cookie`, or membership changed.
    """
    next_auto_disabled = set(auto_disabled_ids)
    file_changed = force_write
    structural_changed = force_write
    cfg_data["museai_accounts"] = accounts
    for acc, res in zip(accounts, results):
        f_chg, s_chg = _apply_disk_result_to_account(acc, res, auto_disabled_ids, next_auto_disabled)
        file_changed = file_changed or f_chg
        structural_changed = structural_changed or s_chg
    top_f, top_s = _update_top_level_primary_cfg(cfg_data, accounts, primary)
    file_changed = file_changed or top_f
    structural_changed = structural_changed or top_s
    if file_changed:
        write_text_atomic_0600(cfg_path, json.dumps(cfg_data, indent=2) + "\n")
    return structural_changed, next_auto_disabled


def count_inflight_media_jobs(
    state_dir: Path,
    *,
    max_age_secs: int = 900,
    now_epoch: float | None = None,
) -> int:
    """Count active `video_jobs` and `image_jobs` records in non-terminal states so cron never kills active renders."""
    now_ts = float(now_epoch if now_epoch is not None else time.time())
    cutoff = now_ts - max(30, int(max_age_secs))
    inflight = 0
    for subdir_name in ("video_jobs", "image_jobs"):
        job_dir = state_dir / subdir_name
        if not job_dir.is_dir():
            continue
        try:
            entries = list(job_dir.glob("*.json"))
        except OSError:
            continue
        for entry in entries:
            try:
                raw = json.loads(entry.read_text(encoding="utf-8"))
            except (OSError, ValueError, TypeError):
                continue
            if not isinstance(raw, dict):
                continue
            status = str(raw.get("status") or "").strip().lower()
            if status not in _INFLIGHT_JOB_STATUSES:
                continue
            created_at = float(raw.get("created_at") or 0.0)
            last_activity = float(raw.get("last_activity_at") or 0.0)
            ref_ts = max(created_at, last_activity)
            if ref_ts <= 0.0:
                try:
                    ref_ts = entry.stat().st_mtime
                except OSError:
                    ref_ts = 0.0
            if ref_ts >= cutoff:
                inflight += 1
    return inflight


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
