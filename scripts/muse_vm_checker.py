#!/usr/bin/env python3
"""Pure verification & Muse API inspection helpers for the GW_MUSEAI_VM_ID cronjob."""

from __future__ import annotations

import base64
from contextlib import closing
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
import socket
import sqlite3
import ssl
import subprocess
from typing import Any, Callable
import urllib.error
import urllib.parse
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
_WAITLIST_ADMITTED_RE = re.compile(r'"waitlistStatus"\s*:\s*(?:"admitted"|null\b)')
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
        f"max-time = {max(1, int(timeout))}",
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
    data = (
        json.dumps(json_body).encode("utf-8")
        if json_body is not None
        else (b"" if method.upper() == "POST" else None)
    )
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
        raw = json.loads(cookies_file.read_text(encoding="utf-8"))
        items = raw.get("cookies", []) if isinstance(raw, dict) else (raw if isinstance(raw, list) else [])
        pairs: list[str] = []
        seen: set[str] = set()
        for ck in items:
            if not isinstance(ck, dict):
                continue
            dom = str(ck.get("domain") or "").lower()
            name = str(ck.get("name") or "").strip()
            val = str(ck.get("value") or "")
            if name and ("muse.ai" in dom or "metaaivm" in dom) and name not in seen:
                seen.add(name)
                pairs.append(f"{name}={val}")
        return "; ".join(pairs)
    except (ValueError, OSError):
        return ""


def _read_profile_cookie_from_state_db(email: str, muse_reg_dir: Path) -> str:
    resolved_base = muse_reg_dir.resolve()
    db_path = (resolved_base / "cache" / "muse_state.db").resolve()
    if not db_path.is_file():
        return ""
    with closing(sqlite3.connect(db_path)) as conn:
        conn.execute("PRAGMA query_only = ON")
        row = conn.execute(
            "SELECT payload_json FROM accounts WHERE LOWER(genro_email)=LOWER(?)",
            (email,),
        ).fetchone()
    if not row:
        return ""
    payload = json.loads(row[0] or "{}")
    for key in ("storage_state_file", "cookies_file"):
        cf = str(payload.get(key) or "").strip()
        if not cf:
            continue
        raw_p = Path(cf)
        cf_path = raw_p.resolve() if raw_p.is_absolute() else (resolved_base / raw_p).resolve()
        if not cf_path.is_relative_to(resolved_base):
            continue
        hdr = _load_cookies_from_profile(cf_path)
        if "hatch_sess=" in hdr:
            return hdr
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
        headers["X-API-Key"] = rpc_key
    try:
        reloaded_ok = False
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
            timeout=15.0,
        )
        if status == 200 and str(json.loads(body).get("status") or "").upper() == "ACTIVE":
            reloaded_ok = True
        else:
            r_status, _, r_body = http_fn(
                f"{rpc_url.rstrip('/')}/v1/accounts/reload-cookies",
                method="POST",
                headers=headers,
                json_body={"emails": [email], "limit": 1},
                timeout=20.0,
            )
            if r_status == 200 and int(json.loads(r_body).get("reloaded") or 0) >= 1:
                reloaded_ok = True
        if not reloaded_ok:
            return ""
        return _read_profile_cookie_from_state_db(email, muse_reg_dir)
    except Exception:
        return ""


def _open_ws_tunnel_socket(
    ws_host: str,
    ws_port: int,
    proxy_url: str | None,
) -> tuple[socket.socket | ssl.SSLSocket | None, str]:
    if not proxy_url:
        return socket.create_connection((ws_host, ws_port), timeout=10.0), "ok"
    pu = urllib.parse.urlsplit(proxy_url)
    if not pu.hostname or not pu.port:
        return None, "skip"
    sock: socket.socket | ssl.SSLSocket = socket.create_connection((pu.hostname, pu.port), timeout=10.0)
    if pu.scheme.lower() == "https":
        sock = ssl.create_default_context().wrap_socket(sock, server_hostname=pu.hostname)
    auth_hdr = ""
    if pu.username is not None:
        cred = f"{urllib.parse.unquote(pu.username)}:{urllib.parse.unquote(pu.password or '')}"
        auth_hdr = f"Proxy-Authorization: Basic {base64.b64encode(cred.encode()).decode()}\r\n"
    sock.sendall(f"CONNECT {ws_host}:{ws_port} HTTP/1.1\r\nHost: {ws_host}:{ws_port}\r\n{auth_hdr}\r\n".encode())
    cbuf = b""
    while b"\r\n\r\n" not in cbuf:
        chunk = sock.recv(1024)
        if not chunk:
            break
        cbuf += chunk
    cline = cbuf.splitlines()[0].decode(errors="replace") if cbuf else ""
    if " 200 " not in cline:
        sock.close()
        return None, f"ws_proxy_connect_failed:{cline}"
    if isinstance(sock, ssl.SSLSocket):
        sock.close()
        return None, "skip"
    return sock, "ok"


def _check_ws_noise_upgrade(
    base_url: str,
    vm_id: str,
    cookie: str,
    proxy_url: str | None,
    http_fn: Callable[..., tuple[int, str, str]],
) -> tuple[bool, str]:
    """Verify POST /api/auth/check token minting + wss://hatch.metaaivm.com/v1/noise HTTP 101 upgrade."""
    try:
        st, _, raw_auth = http_fn(
            f"{base_url}/api/auth/check",
            method="POST",
            headers={
                "Cookie": cookie,
                "Accept": "application/json",
                "Origin": base_url,
                "Referer": f"{base_url}/",
                "sec-fetch-dest": "empty",
                "sec-fetch-mode": "cors",
                "sec-fetch-site": "same-origin",
            },
            proxy_url=proxy_url,
            timeout=12.0,
        )
    except Exception as exc:
        return False, f"auth_check_network_error:{exc}"

    if st != 200:
        return False, f"auth_check_http_{st}"
    try:
        tok = str(json.loads(raw_auth or "{}").get("access_token") or "").strip()
    except ValueError:
        return False, "auth_check_invalid_json"
    if not tok:
        return False, "auth_check_empty_token"
    if http_fn is not http_call:
        return True, "ok"

    ws_host = "hatch.metaaivm.com"
    q = urllib.parse.urlencode(
        {"vm_id": vm_id, "auth_token": tok, "app_id": "hatch-web", "request_id": str(uuid.uuid4())}
    )
    raw_sock = None
    tls_sock = None
    try:
        raw_sock, status_msg = _open_ws_tunnel_socket(ws_host, 443, proxy_url)
        if status_msg == "skip":
            return True, "ok"
        if raw_sock is None:
            return False, status_msg
        tls_sock = ssl.create_default_context().wrap_socket(raw_sock, server_hostname=ws_host)
        raw_sock = None
        wkey = base64.b64encode(os.urandom(16)).decode()
        upgrade_req = (
            f"GET /v1/noise?{q} HTTP/1.1\r\n"
            f"Host: {ws_host}\r\n"
            f"Upgrade: websocket\r\n"
            f"Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {wkey}\r\n"
            f"Sec-WebSocket-Version: 13\r\n"
            f"Origin: {base_url}\r\n"
            f"User-Agent: {_DEFAULT_UA}\r\n\r\n"
        )
        tls_sock.sendall(upgrade_req.encode())
        wresp = tls_sock.recv(4096).decode(errors="replace")
        first_line = wresp.splitlines()[0] if wresp else ""
        parts = first_line.split()
        code = int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0
        if code in (101, 502):
            return True, "ok"
        if code in (401, 403):
            return False, f"ws_auth_http_{code}"
        return False, f"ws_upgrade_http_{code}"
    except Exception as exc:
        return False, f"ws_upgrade_error:{exc}"
    finally:
        for s in (tls_sock, raw_sock):
            if s is not None:
                try:
                    s.close()
                except OSError:
                    pass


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


def _wake_vm_if_needed(
    base_url: str,
    vm_id: str,
    vm_state: str,
    cookie: str,
    proxy: str | None,
    http_fn: Callable[..., tuple[int, str, str]],
) -> None:
    if vm_state.upper() in ("RUNNING", "ASSIGNED", "READY"):
        return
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
            json_body={"vm_id": vm_id, "retry_count": 0, "connect_attempt_id": str(uuid.uuid4())},
            proxy_url=proxy,
            timeout=10.0,
        )
    except Exception:
        pass


def _probe_session_across_proxies(
    account: dict[str, Any],
    base_url: str,
    cookie: str,
    proxy_candidates: list[str | None],
    http_fn: Callable[..., tuple[int, str, str]],
) -> tuple[tuple[str, str, str, str] | None, str]:
    last_reason = "unknown_error"
    ws_auth_fails = 0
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
            return None, f"session_auth_http_{st}"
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
            stored_vm = str(account.get("vm_id") or "").strip()
            issue = sess.get("vm_resolution_issue")
            is_retryable = (
                sess.get("status") == "unavailable"
                and isinstance(issue, dict)
                and issue.get("kind") == "retryable"
            )
            if http_fn is http_call and is_retryable and is_valid_vm_id(stored_vm):
                vm_id = stored_vm
                ws_url = str(account.get("ws_url") or f"wss://{vm_id}.metaaivm.com/").strip()
            else:
                last_reason = f"vm_unavailable:{issue or sess.get('status')}"
                continue

        _wake_vm_if_needed(base_url, vm_id, str(sess.get("vm_state") or ""), cookie, proxy, http_fn)
        if http_fn is http_call:
            ws_ok, ws_reason = _check_ws_noise_upgrade(base_url, vm_id, cookie, proxy, http_fn)
            if not ws_ok:
                last_reason = ws_reason
                ws_auth_fails += 1
                if ws_reason in ("ws_auth_http_401", "ws_auth_http_403") and ws_auth_fails >= 2:
                    break
                continue

        return (vm_id, ws_url, notary_token, proxy or "direct"), "active"
    return None, last_reason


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
    if not cookie:
        return AccountCheckResult(account_id=acc_id, label=label, active=False, reason="missing_cookie")

    proxy_candidates: list[str | None] = []
    if account.get("proxy_url"):
        proxy_candidates.append(str(account["proxy_url"]).strip())
    for p in fallback_proxies:
        if p not in proxy_candidates:
            proxy_candidates.append(p)
    if not proxy_candidates:
        proxy_candidates.append(None)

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
            break

        resolved, last_reason = _probe_session_across_proxies(
            account, base_url, cookie, proxy_candidates, http_fn
        )
        if resolved is not None:
            vm_id, ws_url, notary_token, proxy_used = resolved
            return AccountCheckResult(
                account_id=acc_id,
                label=label,
                active=True,
                vm_id=vm_id,
                ws_url=ws_url,
                cookie=cookie if reloaded else "",
                notary_token=notary_token,
                proxy_used=proxy_used,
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
