#!/usr/bin/env python3
"""Pure verification & Muse API inspection helpers for the GW_MUSEAI_VM_ID cronjob."""

from __future__ import annotations

from dataclasses import dataclass
import json
from pathlib import Path
import re
import sqlite3
import subprocess
from typing import Any, Callable
import urllib.error
import urllib.request
import uuid

BAN_MARKERS = (
    "account suspended",
    "we suspended",
    "account has been locked",
    "account has been disabled",
    "your account is disabled",
    "your account has been suspended",
    "confirm that you're human",
    "confirm that you’re human",
    "confirm it's you with a card",
    "confirm it’s you with a card",
    "human verification",
    "card verification",
    "confirm your age",
    "ccv_required",
)

_HAS_HATCH_RE = re.compile(r'"hasHatchAccess"\s*:\s*true\b')
_WAITLIST_ADMITTED_RE = re.compile(r'"waitlistStatus"\s*:\s*"admitted"')
_INVALID_VM_IDS = {"", ".", "vm-438"}
_DEFAULT_UA = (
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) "
    "AppleWebKit/537.36 (KHTML, like Gecko) Chrome/154.0.0.0 Safari/537.36"
)


@dataclass
class AccountCheckResult:
    account_id: str
    label: str
    active: bool
    vm_id: str = ""
    ws_url: str = ""
    cookie: str = ""
    access_token: str = ""
    notary_token: str = ""
    proxy_used: str = ""
    reason: str = ""
    reloaded_cookie: bool = False


def is_valid_vm_id(vm_id: str | None) -> bool:
    return bool(vm_id) and vm_id.strip() not in _INVALID_VM_IDS


def extract_vm_and_ws_from_session(session: dict[str, Any]) -> tuple[str, str, str]:
    """Extract (vm_id, ws_url, notary_token) from Muse /api/session payload."""
    vms = session.get("vms") if isinstance(session.get("vms"), list) else []
    preferred = next(
        (vm for vm in vms if isinstance(vm, dict) and vm.get("is_preferred") is True),
        None,
    )
    if preferred is None:
        preferred = next(
            (vm for vm in vms if isinstance(vm, dict) and vm.get("endpoint_url")),
            None,
        )
    if preferred is None and vms and isinstance(vms[0], dict):
        preferred = vms[0]

    vm_id = str(
        session.get("vm_id")
        or (preferred.get("vm_id") or preferred.get("id") if preferred else "")
        or ""
    ).strip()
    ws_url = str(
        session.get("endpoint_url")
        or (preferred.get("endpoint_url") if preferred else "")
        or ""
    ).strip()
    notary = str(
        session.get("notary_token")
        or (preferred.get("notary_token") if preferred else "")
        or ""
    ).strip()
    return vm_id, ws_url, notary


def inspect_muse_ssr_html(html: str, final_url: str) -> tuple[bool, str]:
    """Return (ok, reason) from Muse SSR HTML + final URL."""
    low_url = (final_url or "").lower()
    if "/login" in low_url:
        return False, "cookie_expired_login_redirect"
    if "/access" in low_url:
        return False, "no_hatch_access_redirect"

    unescaped = (html or "").replace('\\"', '"')
    low = unescaped.lower()
    for marker in BAN_MARKERS:
        if marker in low:
            return False, f"ban_or_verification_gate:{marker}"

    if not _HAS_HATCH_RE.search(unescaped):
        return False, "missing_hasHatchAccess"
    if not _WAITLIST_ADMITTED_RE.search(unescaped):
        return False, "waitlist_not_admitted"
    return True, "ok"


def _build_opener(proxy_url: str | None) -> urllib.request.OpenerDirector:
    proxy_handler = (
        urllib.request.ProxyHandler({"http": proxy_url, "https": proxy_url})
        if proxy_url
        else urllib.request.ProxyHandler({})
    )
    return urllib.request.build_opener(proxy_handler)


def _escape_curl_cfg(value: str) -> str:
    return value.replace("\\", "\\\\").replace('"', '\\"').replace("\r", "").replace("\n", "")


def _https_proxy_http_call(
    url: str,
    *,
    method: str,
    headers: dict[str, str],
    json_body: dict[str, Any] | None,
    proxy_url: str,
    timeout: float,
) -> tuple[int, str, str]:
    try:
        import httpx  # type: ignore

        with httpx.Client(proxy=proxy_url, timeout=timeout, follow_redirects=True) as client:
            resp = client.request(method, url, headers=headers, json=json_body)
            return resp.status_code, str(resp.url), resp.text
    except ImportError:
        pass

    marker = f"__CURL_META_{uuid.uuid4().hex}__"
    cfg_lines = [
        f'proxy = "{_escape_curl_cfg(proxy_url)}"',
        f'url = "{_escape_curl_cfg(url)}"',
        f'request = "{_escape_curl_cfg(method)}"',
        f'max-time = {max(1, int(timeout))}',
    ]
    for k, v in headers.items():
        cfg_lines.append(f'header = "{_escape_curl_cfg(f"{k}: {v}")}"')
    if json_body is not None:
        body_str = json.dumps(json_body)
        cfg_lines.append(f'data = "{_escape_curl_cfg(body_str)}"')
    proc = subprocess.run(
        ["curl", "-sS", "-L", "-K", "-", "-w", f"\n{marker}:%{{http_code}}:%{{url_effective}}"],
        input="\n".join(cfg_lines) + "\n",
        text=True,
        capture_output=True,
        timeout=timeout + 5.0,
        check=False,
    )
    if proc.returncode != 0 or f"\n{marker}:" not in proc.stdout:
        raise urllib.error.URLError(proc.stderr.strip() or f"curl exited with {proc.returncode}")
    body, _, meta = proc.stdout.rpartition(f"\n{marker}:")
    code_str, _, eff_url = meta.strip().partition(":")
    return int(code_str), eff_url.strip(), body


def http_call(
    url: str,
    *,
    method: str = "GET",
    headers: dict[str, str] | None = None,
    json_body: dict[str, Any] | None = None,
    proxy_url: str | None = None,
    timeout: float = 15.0,
) -> tuple[int, str, str]:
    hdrs = {"User-Agent": _DEFAULT_UA, **(headers or {})}
    if json_body is not None:
        hdrs.setdefault("Content-Type", "application/json")
    if proxy_url and proxy_url.lower().startswith("https://"):
        return _https_proxy_http_call(
            url, method=method, headers=hdrs, json_body=json_body, proxy_url=proxy_url, timeout=timeout
        )
    opener = _build_opener(proxy_url)
    data = json.dumps(json_body).encode("utf-8") if json_body is not None else None
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    try:
        with opener.open(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            return resp.status, str(resp.geturl()), raw
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace") if exc.fp else ""
        return exc.code, str(exc.geturl()), body


def _load_cookies_from_profile(cookies_file: Path) -> str:
    if not cookies_file.exists():
        return ""
    try:
        items = json.loads(cookies_file.read_text(encoding="utf-8"))
        pairs = [
            f"{str(ck.get('name') or '').strip()}={str(ck.get('value') or '')}"
            for ck in items
            if isinstance(ck, dict)
            and "muse.ai" in str(ck.get("domain") or "").lower()
            and str(ck.get("name") or "").strip()
        ]
        return "; ".join(pairs)
    except (ValueError, OSError):
        return ""


def _try_reload_cookie_via_rpc(
    email: str,
    *,
    rpc_url: str,
    rpc_key: str,
    muse_reg_dir: Path,
    http_fn: Callable[..., tuple[int, str, str]],
) -> str:
    if not email or "@" not in email or not rpc_url:
        return ""
    headers = {"Accept": "application/json"}
    if rpc_key:
        headers["Authorization"] = f"Bearer {rpc_key}"
    try:
        status, _, body = http_fn(
            f"{rpc_url.rstrip('/')}/v1/accounts/check",
            method="POST",
            headers=headers,
            json_body={
                "email": email,
                "capture_proof": False,
                "refresh_balance": False,
                "auto_reload": True,
                "fast_http": False,
            },
            timeout=90.0,
        )
        if status != 200 or str(json.loads(body).get("status") or "").upper() != "ACTIVE":
            return ""
        db_path = muse_reg_dir / "cache" / "muse_state.db"
        if not db_path.exists():
            return ""
        conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
        row = conn.execute(
            "SELECT payload_json FROM accounts WHERE LOWER(genro_email)=LOWER(?)",
            (email,),
        ).fetchone()
        conn.close()
        if not row:
            return ""
        cf = str(json.loads(row[0] or "{}").get("cookies_file") or "")
        if not cf:
            return ""
        cf_path = Path(cf) if Path(cf).is_absolute() else (muse_reg_dir / cf)
        return _load_cookies_from_profile(cf_path)
    except Exception:
        return ""


def _check_ssr_active(
    base_url: str,
    cookie: str,
    fallback_proxy: str | None,
    http_fn: Callable[..., tuple[int, str, str]],
) -> tuple[bool, str]:
    ssr_reason = "ssr_unreachable"
    for ssr_proxy in (None, fallback_proxy):
        try:
            st, final_url, html = http_fn(
                f"{base_url}/",
                method="GET",
                headers={
                    "Cookie": cookie,
                    "Accept": "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                },
                proxy_url=ssr_proxy,
                timeout=15.0,
            )
            if st in (401, 403):
                return False, f"ssr_http_{st}"
            if st == 200:
                return inspect_muse_ssr_html(html, final_url)
            ssr_reason = f"ssr_http_{st}"
        except Exception as exc:
            ssr_reason = f"ssr_network_error:{exc}"
    return False, ssr_reason


def verify_account_status(
    account: dict[str, Any],
    *,
    fallback_proxies: list[str],
    rpc_url: str = "",
    rpc_key: str = "",
    muse_reg_dir: Path | None = None,
    http_fn: Callable[..., tuple[int, str, str]] = http_call,
) -> AccountCheckResult:
    """Verify Muse account health & retrieve live GW_MUSEAI_VM_ID and ws_url."""
    acc_id = str(account.get("id") or "").strip()
    label = str(account.get("label") or acc_id).strip()
    base_url = str(account.get("base_url") or "https://muse.ai").strip().rstrip("/")
    cookie = str(account.get("cookie") or "").strip()
    proxy_candidates: list[str | None] = []
    if account.get("proxy_url"):
        proxy_candidates.append(str(account["proxy_url"]).strip())
    for p in fallback_proxies:
        if p not in proxy_candidates:
            proxy_candidates.append(p)
    if not proxy_candidates:
        proxy_candidates.append(None)

    if not cookie:
        return AccountCheckResult(account_id=acc_id, label=label, active=False, reason="missing_cookie")

    reloaded = False
    last_reason = "unknown_error"

    for attempt_reload in range(2):
        ssr_ok, ssr_reason = _check_ssr_active(base_url, cookie, proxy_candidates[0], http_fn)
        if not ssr_ok:
            last_reason = ssr_reason
            can_reload = (
                attempt_reload == 0
                and ("cookie_expired" in ssr_reason or "401" in ssr_reason or "403" in ssr_reason)
                and muse_reg_dir is not None
                and "@" in label
            )
            if can_reload and muse_reg_dir is not None:
                new_cookie = _try_reload_cookie_via_rpc(
                    label, rpc_url=rpc_url, rpc_key=rpc_key, muse_reg_dir=muse_reg_dir, http_fn=http_fn
                )
                if new_cookie:
                    cookie = new_cookie
                    reloaded = True
                    continue
            return AccountCheckResult(
                account_id=acc_id,
                label=label,
                active=False,
                cookie=cookie if reloaded else "",
                reason=last_reason,
                reloaded_cookie=reloaded,
            )

        for proxy in proxy_candidates:
            try:
                st, _, body = http_fn(
                    f"{base_url}/api/session?vm_state=live",
                    method="GET",
                    headers={
                        "Cookie": cookie,
                        "Accept": "application/json",
                        "Origin": base_url,
                        "Referer": f"{base_url}/",
                    },
                    proxy_url=proxy,
                    timeout=15.0,
                )
            except Exception as exc:
                last_reason = f"session_proxy_error:{exc}"
                continue

            if st in (401, 403):
                last_reason = f"session_auth_http_{st}"
                break
            if st != 200:
                last_reason = f"session_http_{st}"
                continue

            try:
                sess = json.loads(body)
            except ValueError:
                last_reason = "session_invalid_json"
                continue

            vm_id, ws_url, notary_token = extract_vm_and_ws_from_session(sess)
            if not is_valid_vm_id(vm_id):
                last_reason = f"vm_unavailable:{sess.get('vm_resolution_issue') or sess.get('status')}"
                continue

            vm_state = str(sess.get("vm_state") or "").upper()
            if vm_state not in ("RUNNING", "ASSIGNED", "READY"):
                try:
                    http_fn(
                        f"{base_url}/api/hatch/vm/wake",
                        method="POST",
                        headers={
                            "Cookie": cookie,
                            "Accept": "application/json",
                            "Origin": base_url,
                            "Referer": f"{base_url}/",
                        },
                        json_body={
                            "vm_id": vm_id,
                            "retry_count": 0,
                            "connect_attempt_id": str(uuid.uuid4()),
                        },
                        proxy_url=proxy,
                        timeout=10.0,
                    )
                except Exception:
                    pass

            return AccountCheckResult(
                account_id=acc_id,
                label=label,
                active=True,
                vm_id=vm_id,
                ws_url=ws_url,
                cookie=cookie if reloaded else "",
                notary_token=notary_token,
                proxy_used=proxy or "direct",
                reason="active",
                reloaded_cookie=reloaded,
            )

        if attempt_reload == 0 and "auth" in last_reason and muse_reg_dir is not None and "@" in label:
            new_cookie = _try_reload_cookie_via_rpc(
                label, rpc_url=rpc_url, rpc_key=rpc_key, muse_reg_dir=muse_reg_dir, http_fn=http_fn
            )
            if new_cookie:
                cookie = new_cookie
                reloaded = True
                continue
        break

    return AccountCheckResult(
        account_id=acc_id,
        label=label,
        active=False,
        cookie=cookie if reloaded else "",
        reason=last_reason,
        reloaded_cookie=reloaded,
    )


def select_primary_active_account(
    results: list[AccountCheckResult],
    previous_primary_id: str | None,
) -> tuple[AccountCheckResult | None, bool]:
    """Select active primary account, switching to the next active one if previous became inactive."""
    active = [r for r in results if r.active and is_valid_vm_id(r.vm_id)]
    if not active:
        return None, False
    if not previous_primary_id:
        return active[0], False

    prev_idx = next((i for i, r in enumerate(results) if r.account_id == previous_primary_id), None)
    if prev_idx is None:
        return active[0], True

    if results[prev_idx].active and is_valid_vm_id(results[prev_idx].vm_id):
        return results[prev_idx], False

    n = len(results)
    for offset in range(1, n + 1):
        cand = results[(prev_idx + offset) % n]
        if cand.active and is_valid_vm_id(cand.vm_id):
            return cand, True
    return active[0], True
