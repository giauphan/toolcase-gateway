"""Strict funded old 1B/2B eligibility filter, SOLD/0B eviction, and replenishment for Toolcase Gateway Studio pool.

Guarantees:
  - Blank 0B unredeemed accounts (invite_redeemed=0, empty invite_code, ready_for_invite=1, or 0B token markers,
    including phone-registered accounts) are NEVER added to `/muse-accounts` video & image workers.
  - Any account SOLD or attached to an order (`status='SOLD' OR order_id IS NOT NULL`) in `shop.db` (matched via
    `email`, `swapped_to_email`, `credentials` `hatch_sess` token, or active `orders.customer_input`) is IMMEDIATELY
    evicted from `museai_accounts`, `studio_recycled_1b.json`, and `.gw_state/threads/`.
  - All unsold active Studio pool accounts are kept locked under dedicated `STUDIO_RESERVE_SENTINEL`
    (`9999-12-29T23:59:59`) in `shop.db` so shopbot `/checkmuse` (`9999-12-31T23:59:59`) never unlocks them.
"""

from __future__ import annotations

from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from dataclasses import dataclass
from datetime import datetime, timezone
import json
from pathlib import Path
import re
import sqlite3
import sys
from typing import Any, Callable, Mapping

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

from muse_studio_recycler import (  # noqa: E402
    ensure_studio_pool_reserved_in_shop,
    remove_from_recycle_ledger,
    reserve_1b_for_studio,
)
from muse_vm_checker import (  # noqa: E402
    AccountCheckResult,
    _load_cookies_from_profile,
    is_valid_vm_id,
    verify_account_status,
)

ALLOWED_STUDIO_TOKEN_TIERS = frozenset({"1B", "2B"})
DEFAULT_SHOP_DB_PATH = Path("/home/ubuntu/projects/tg-shop-workflow/data/shop.db")
_LOOPBACK_HTTP_SCHEME = "http"
_HATCH_SESS_RE = re.compile(r"(?:^|;\s*)hatch_sess=([^;\s]+)")
_ZERO_BALANCE_PREFIXES = ("0b", "0 token", "0.0b", "free plan", "0 left")
_PERMANENT_DEAD_COOKIE_REASONS = frozenset(
    {
        "cookie_expired_login_redirect",
        "no_hatch_access_redirect",
        "missing_hasHatchAccess",
        "waitlist_not_admitted",
        "ssr_http_401",
        "ssr_http_403",
        "session_auth_http_401",
        "session_auth_http_403",
        "auth_check_http_401",
        "auth_check_http_403",
        "ws_auth_http_401",
        "ws_auth_http_403",
    }
)
_RawAccountTuple = tuple[int, str, str, str, int, int, str]


@dataclass
class _PoolCandidate:
    email: str
    item: dict[str, Any]
    details: dict[str, Any]
    cookie: str
    hatch_tok: str


@dataclass
class _PoolSeenSet:
    ids: set[str]
    labels: set[str]
    hatch_tokens: set[str]
    vm_ids: set[str]


@dataclass
class _ReplenishContext:
    accounts: list[dict[str, Any]]
    results: list[AccountCheckResult]
    seen: _PoolSeenSet
    proxy_url: str
    fallback_proxies: list[str]
    avail_emails: set[str]
    shop_db: Path
    state_dir: Path
    now_iso: str
    verify_fn: Callable[..., AccountCheckResult]


def extract_hatch_sess_token(cookie_header: str) -> str:
    """Extract raw `hatch_sess` token value from a Cookie header for deduplication."""
    match = _HATCH_SESS_RE.search(cookie_header or "")
    return match.group(1).strip() if match else ""


def is_permanent_cookie_failure(reason: str) -> bool:
    """Return True if `verify_account_status` failed due to a definitively expired/revoked cookie or gate."""
    clean = (reason or "").strip()
    if not clean:
        return False
    if clean in _PERMANENT_DEAD_COOKIE_REASONS:
        return True
    return clean.startswith("ban_or_verification_gate:")


def is_zero_token_balance_marker(raw_balance: Any) -> bool:
    """Return True if a recorded balance string explicitly denotes 0B / 0 tokens / unredeemed Free plan."""
    text = str(raw_balance or "").strip().lower()
    if not text:
        return False
    if text in {"0", "0b", "none", "free"}:
        return True
    return any(text.startswith(prefix) for prefix in _ZERO_BALANCE_PREFIXES) or "0b token" in text


def is_funded_1b_2b_account(
    *,
    invite_redeemed: Any,
    ready_for_invite: Any,
    invite_code: Any,
    token_tier: Any,
    details: Mapping[str, Any] | None = None,
) -> tuple[bool, str]:
    """Validate whether a `muse_state.db` account is a funded 1B or 2B account eligible for Studio video/image."""
    det = details or {}
    if int(invite_redeemed or 0) != 1 or det.get("invite_redeemed") is False:
        return False, "unredeemed_0b_account"
    if int(ready_for_invite or 0) != 0:
        return False, "ready_for_invite_pool"
    if not str(invite_code or "").strip():
        return False, "missing_invite_code_0b"
    tier = str(token_tier or "").strip().upper()
    if tier not in ALLOWED_STUDIO_TOKEN_TIERS:
        return False, f"disallowed_token_tier:{tier or 'EMPTY'}"
    if det.get("reserved_for_upgrade"):
        return False, "reserved_for_upgrade"
    for bal_key in ("token_balance", "usage_token_balance", "last_token_balance"):
        if is_zero_token_balance_marker(det.get(bal_key)):
            return False, f"zero_token_balance:{bal_key}"
    return True, "ok"


def _parse_payload_details(raw_payload: Any) -> tuple[dict[str, Any], dict[str, Any]]:
    try:
        item = json.loads(str(raw_payload or "{}"))
        if not isinstance(item, dict):
            return {}, {}
    except ValueError:
        return {}, {}
    raw_det = item.get("details")
    det = dict(raw_det) if isinstance(raw_det, dict) else {}
    return item, det


def _mark_cookie_expired_row(
    mconn: sqlite3.Connection,
    email_low: str,
    item: dict[str, Any],
    det: dict[str, Any],
    reason: str,
    now_iso: str,
) -> None:
    det["last_studio_probe_reason"] = (reason or "cookie_expired")[:160]
    det["cookie_expired_at"] = now_iso
    item["details"] = det
    mconn.execute(
        "UPDATE accounts SET cookie_expired=1, ready_for_invite=0, payload_json=? "
        "WHERE LOWER(genro_email)=? AND cookie_expired=0",
        (json.dumps(item), email_low),
    )


def reconcile_dead_pool_cookies_in_state_db(
    results: list[AccountCheckResult],
    *,
    muse_reg_dir: Path | None,
) -> int:
    """Flag `cookie_expired=1` in `muse_state.db` for existing Studio pool accounts with permanently dead cookies."""
    if muse_reg_dir is None or not results:
        return 0
    dead = [
        (r.label.strip().lower(), r.reason)
        for r in results
        if not r.active and "@" in r.label and is_permanent_cookie_failure(r.reason)
    ]
    if not dead:
        return 0
    muse_db = muse_reg_dir / "cache" / "muse_state.db"
    if not muse_db.is_file():
        return 0
    flagged = 0
    now_iso = datetime.now(timezone.utc).isoformat()
    try:
        with closing(sqlite3.connect(muse_db.resolve(), timeout=5.0)) as mconn:
            for email_low, reason in dead:
                row = mconn.execute(
                    "SELECT cookie_expired, payload_json FROM accounts WHERE LOWER(genro_email)=?",
                    (email_low,),
                ).fetchone()
                if row is None or int(row[0] or 0) != 0:
                    continue
                item, det = _parse_payload_details(row[1])
                _mark_cookie_expired_row(mconn, email_low, item, det, reason, now_iso)
                flagged += 1
            if flagged > 0:
                mconn.commit()
    except (sqlite3.Error, OSError):
        return flagged
    return flagged


def _restore_or_retire_evicted_blank_row(
    mconn: sqlite3.Connection,
    email_low: str,
    invite_redeemed: int,
    invite_code: str,
    cookie_expired: int,
    raw_payload: str,
    acc_entry: Mapping[str, Any],
) -> None:
    """Restore healthy mistakenly imported 0B blank accounts to ready_for_invite=1; retire dead cookies."""
    if invite_redeemed != 0 and invite_code.strip():
        return
    item, det = _parse_payload_details(raw_payload)
    if det.get("imported_target") != "toolcase_gateway":
        return
    det.pop("imported_target", None)
    det.pop("imported_at", None)
    was_enabled = acc_entry.get("enabled", True) is not False
    if was_enabled and cookie_expired == 0:
        det["ready_for_invite_bot"] = True
        item["details"] = det
        mconn.execute(
            "UPDATE accounts SET ready_for_invite=1, imported_to_shopbot=0, payload_json=? "
            "WHERE LOWER(genro_email)=?",
            (json.dumps(item), email_low),
        )
        return
    det["ready_for_invite_bot"] = False
    item["details"] = det
    mconn.execute(
        "UPDATE accounts SET ready_for_invite=0, cookie_expired=1, payload_json=? "
        "WHERE LOWER(genro_email)=?",
        (json.dumps(item), email_low),
    )


def _evaluate_account_for_eviction(
    mconn: sqlite3.Connection,
    acc: dict[str, Any],
) -> bool:
    """Return True if `acc` should be kept, or False if evicted (reconciling `muse_state.db`)."""
    label = str(acc.get("label") or "").strip()
    if "@" not in label:
        return True
    row = mconn.execute(
        "SELECT invite_redeemed, invite_code, token_tier, cookie_expired, payload_json "
        "FROM accounts WHERE LOWER(genro_email)=LOWER(?)",
        (label,),
    ).fetchone()
    if row is None:
        return True
    inv_red, inv_code, tok_tier, ck_exp, raw_payload = (
        int(row[0] or 0),
        str(row[1] or ""),
        str(row[2] or ""),
        int(row[3] or 0),
        str(row[4] or "{}"),
    )
    _, det = _parse_payload_details(raw_payload)
    eligible, _ = is_funded_1b_2b_account(
        invite_redeemed=inv_red,
        ready_for_invite=0,
        invite_code=inv_code,
        token_tier=tok_tier,
        details=det,
    )
    if eligible:
        return True
    _restore_or_retire_evicted_blank_row(mconn, label.lower(), inv_red, inv_code, ck_exp, raw_payload, acc)
    return False


def _collect_sold_inventory_markers(sc: sqlite3.Connection) -> tuple[set[str], set[str]]:
    inv_cols = {str(r[1]) for r in sc.execute("PRAGMA table_info(inventory)").fetchall()}
    if not inv_cols:
        return set(), set()
    swap_expr = "COALESCE(swapped_to_email, '')" if "swapped_to_email" in inv_cols else "''"
    cred_expr = "COALESCE(credentials, '')" if "credentials" in inv_cols else "''"
    rows = sc.execute(
        f"SELECT COALESCE(email, ''), {swap_expr}, {cred_expr} "
        "FROM inventory WHERE UPPER(COALESCE(status, ''))='SOLD' OR order_id IS NOT NULL"
    ).fetchall()
    emails: set[str] = set()
    tokens: set[str] = set()
    for raw_em, raw_swap, raw_cred in rows:
        for val in (raw_em, raw_swap):
            clean = str(val or "").strip().lower()
            if "@" in clean:
                emails.add(clean)
        cred_str = str(raw_cred or "")
        first = cred_str.split("|", 1)[0].strip().lower()
        if "@" in first and " " not in first and "://" not in first:
            emails.add(first)
        tok = extract_hatch_sess_token(cred_str)
        if tok:
            tokens.add(tok)
    return emails, tokens


def _collect_active_order_emails(sc: sqlite3.Connection) -> set[str]:
    ord_cols = {str(r[1]) for r in sc.execute("PRAGMA table_info(orders)").fetchall()}
    if "customer_input" not in ord_cols:
        return set()
    status_clause = (
        "AND UPPER(COALESCE(status, '')) NOT IN ('EXPIRED', 'REFUNDED')"
        if "status" in ord_cols
        else ""
    )
    rows = sc.execute(
        f"SELECT customer_input FROM orders WHERE customer_input IS NOT NULL AND customer_input != '' {status_clause}"
    ).fetchall()
    emails: set[str] = set()
    for (raw_inp,) in rows:
        for part in str(raw_inp or "").split("|"):
            clean = part.strip().lower()
            if "@" in clean and " " not in clean and "://" not in clean:
                emails.add(clean)
    return emails


def _load_shop_sold_or_ordered_identities(shop_db: Path | None) -> tuple[set[str], set[str]]:
    """Return `(sold_emails, sold_hatch_tokens)` for all SOLD or order-attached rows in `shop.db`."""
    if shop_db is None or not shop_db.is_file():
        return set(), set()
    try:
        with closing(sqlite3.connect(shop_db.resolve(), timeout=5.0)) as sc:
            sc.execute("PRAGMA query_only = ON")
            sold_emails, sold_tokens = _collect_sold_inventory_markers(sc)
            sold_emails.update(_collect_active_order_emails(sc))
            return sold_emails, sold_tokens
    except (sqlite3.Error, OSError):
        return set(), set()


def _is_account_sold_in_shop(
    acc: Mapping[str, Any],
    sold_emails: set[str],
    sold_tokens: set[str],
) -> bool:
    label_low = str(acc.get("label") or "").strip().lower()
    if label_low and label_low in sold_emails:
        return True
    tok = extract_hatch_sess_token(str(acc.get("cookie") or ""))
    return bool(tok and tok in sold_tokens)


def _purge_evicted_account_thread_files(state_dir: Path | None, evicted_ids: set[str]) -> int:
    """Delete persisted `.gw_state/threads/thread-*.json` records belonging to evicted account IDs."""
    if state_dir is None or not evicted_ids:
        return 0
    threads_dir = state_dir / "threads"
    if not threads_dir.is_dir():
        return 0
    removed = 0
    for fp in threads_dir.glob("*.json"):
        try:
            rec = json.loads(fp.read_text(encoding="utf-8"))
        except (ValueError, OSError):
            continue
        if isinstance(rec, dict) and str(rec.get("account_id") or "").strip() in evicted_ids:
            try:
                fp.unlink()
                removed += 1
            except OSError:
                continue
    return removed


def _mark_sold_in_muse_state_db(mconn: sqlite3.Connection | None, sold_labels: list[str]) -> None:
    if mconn is None or not sold_labels:
        return
    for email_low in sold_labels:
        if "@" not in email_low:
            continue
        mconn.execute(
            "UPDATE accounts SET imported_to_shopbot=1, ready_for_invite=0 WHERE LOWER(genro_email)=?",
            (email_low,),
        )


def evict_ineligible_studio_accounts(
    accounts: list[dict[str, Any]],
    *,
    muse_reg_dir: Path | None,
    shop_db: Path | None = None,
    state_dir: Path | None = None,
) -> tuple[list[dict[str, Any]], list[str], list[str]]:
    """Evict SOLD/ordered `shop.db` accounts and 0B/non-1B/2B accounts, self-healing Studio locks."""
    if not accounts:
        return [], [], []

    sold_emails, sold_tokens = _load_shop_sold_or_ordered_identities(shop_db)
    muse_db = (muse_reg_dir / "cache" / "muse_state.db") if muse_reg_dir is not None else None
    has_muse_db = muse_db is not None and muse_db.is_file()
    if not has_muse_db and not sold_emails and not sold_tokens:
        if shop_db is not None and shop_db.is_file():
            kept_emails = [str(a.get("label") or "").strip().lower() for a in accounts]
            ensure_studio_pool_reserved_in_shop(kept_emails, shop_db=shop_db, state_dir=state_dir)
        return list(accounts), [], []

    kept: list[dict[str, Any]] = []
    evicted_ids: list[str] = []
    evicted_labels: list[str] = []
    sold_evicted_labels: list[str] = []

    try:
        mconn = sqlite3.connect(muse_db.resolve(), timeout=5.0) if (has_muse_db and muse_db is not None) else None
        try:
            for acc in accounts:
                label_low = str(acc.get("label") or "").strip().lower()
                if _is_account_sold_in_shop(acc, sold_emails, sold_tokens):
                    acc_id = str(acc.get("id") or "").strip()
                    if acc_id:
                        evicted_ids.append(acc_id)
                    evicted_labels.append(label_low)
                    sold_evicted_labels.append(label_low)
                    continue
                if mconn is not None and not _evaluate_account_for_eviction(mconn, acc):
                    acc_id = str(acc.get("id") or "").strip()
                    if acc_id:
                        evicted_ids.append(acc_id)
                    evicted_labels.append(label_low)
                    continue
                kept.append(acc)
            _mark_sold_in_muse_state_db(mconn, sold_evicted_labels)
            if mconn is not None and evicted_labels:
                mconn.commit()
        finally:
            if mconn is not None:
                mconn.close()
    except (sqlite3.Error, OSError):
        return list(accounts), [], []

    if evicted_labels:
        remove_from_recycle_ledger(evicted_labels, state_dir=state_dir)
    if evicted_ids:
        _purge_evicted_account_thread_files(state_dir, set(evicted_ids))
    if shop_db is not None and shop_db.is_file() and kept:
        kept_emails = [str(a.get("label") or "").strip().lower() for a in kept]
        ensure_studio_pool_reserved_in_shop(kept_emails, shop_db=shop_db, state_dir=state_dir)
    return kept, evicted_ids, evicted_labels


def _load_shop_inventory_sets(shop_db: Path) -> tuple[set[str], set[str]]:
    if not shop_db.is_file():
        return set(), set()
    try:
        with closing(sqlite3.connect(shop_db.resolve(), timeout=5.0)) as sc:
            sc.execute("PRAGMA query_only = ON")
            inv_cols = {str(r[1]) for r in sc.execute("PRAGMA table_info(inventory)").fetchall()}
            swap_expr = "COALESCE(swapped_to_email, '')" if "swapped_to_email" in inv_cols else "''"
            sold_or_resv: set[str] = set()
            for r in sc.execute(
                f"SELECT COALESCE(email, ''), {swap_expr} FROM inventory "
                "WHERE (status IN ('SOLD','RESERVED') OR order_id IS NOT NULL)"
            ):
                for val in r:
                    clean = str(val or "").strip().lower()
                    if "@" in clean:
                        sold_or_resv.add(clean)
            sold_or_resv.update(_collect_active_order_emails(sc))
            avail_emails = {
                (r[0] or "").strip().lower()
                for r in sc.execute(
                    "SELECT email FROM inventory WHERE status='AVAILABLE' AND order_id IS NULL AND email != ''"
                )
            }
            return sold_or_resv, avail_emails
    except (sqlite3.Error, OSError):
        return set(), set()


def _load_saved_profile_cookie(item: Mapping[str, Any], base_dir: Path) -> str:
    resolved_base = base_dir.resolve()
    for key in ("storage_state_file", "cookies_file"):
        rel = str(item.get(key) or "").strip()
        if not rel:
            continue
        raw_p = Path(rel)
        try:
            fp = raw_p.resolve() if raw_p.is_absolute() else (resolved_base / raw_p).resolve()
        except OSError:
            continue
        if not fp.is_relative_to(resolved_base):
            continue
        hdr = _load_cookies_from_profile(fp)
        if "hatch_sess=" in hdr:
            return hdr
    return ""


def _build_account_proxy(template_proxy: str, slot_idx: int) -> str:
    if "@127.0.0.1:3128" in template_proxy and ":" in template_proxy.split("@", 1)[0]:
        pg_pw = template_proxy.split("@", 1)[0].rsplit(":", 1)[1]
        return f"{_LOOPBACK_HTTP_SCHEME}://bridge_resi~US~museacc{slot_idx}~muse~unmetered:{pg_pw}@127.0.0.1:3128"
    return template_proxy


def _next_available_account_id(existing_ids: set[str], start_idx: int) -> tuple[str, int]:
    idx = max(1, start_idx)
    while f"muse-acc-{idx}" in existing_ids:
        idx += 1
    return f"muse-acc-{idx}", idx


def _mark_imported_to_gateway(
    mconn: sqlite3.Connection,
    cand: _PoolCandidate,
    now_iso: str,
) -> None:
    cand.details["imported_target"] = "toolcase_gateway"
    cand.details["imported_at"] = now_iso
    cand.details["ready_for_invite_bot"] = False
    cand.item["details"] = cand.details
    mconn.execute(
        "UPDATE accounts SET imported_to_shopbot=1, ready_for_invite=0, payload_json=? "
        "WHERE LOWER(genro_email)=?",
        (json.dumps(cand.item), cand.email),
    )
    mconn.commit()


def _candidate_priority(email_low: str, tier_upper: str, avail_emails: set[str]) -> int:
    if email_low not in avail_emails:
        return 0
    if tier_upper == "1B":
        return 1
    return 2


def _stage_single_row(
    mconn: sqlite3.Connection,
    row: _RawAccountTuple,
    muse_reg_dir: Path,
    now_iso: str,
) -> tuple[int, str, str, _PoolCandidate] | None:
    seq_order, raw_email, inv_code, tok_tier, inv_red, rdy_inv, raw_payload = row
    ge = str(raw_email or "").strip().lower()
    if not ge:
        return None
    item, det = _parse_payload_details(raw_payload)
    eligible, _ = is_funded_1b_2b_account(
        invite_redeemed=inv_red,
        ready_for_invite=rdy_inv,
        invite_code=inv_code,
        token_tier=tok_tier,
        details=det,
    )
    if not eligible:
        return None
    cookie = _load_saved_profile_cookie(item, muse_reg_dir)
    hatch_tok = extract_hatch_sess_token(cookie)
    if not cookie or not hatch_tok:
        if item.get("storage_state_file") or item.get("cookies_file"):
            _mark_cookie_expired_row(mconn, ge, item, det, "missing_hatch_sess_in_profile", now_iso)
        return None
    tier = str(tok_tier or "").strip().upper()
    return seq_order, tier, hatch_tok, _PoolCandidate(ge, item, det, cookie, hatch_tok)


def _prepare_unique_old_candidates(
    mconn: sqlite3.Connection,
    raw_rows: list[_RawAccountTuple],
    muse_reg_dir: Path,
    avail_emails: set[str],
    sold_or_resv: set[str],
    seen: _PoolSeenSet,
    now_iso: str,
) -> list[_PoolCandidate]:
    """Filter eligible 1B/2B rows, flag missing `hatch_sess` files, and reject cross-account shared cookies."""
    staged: list[tuple[int, int, _PoolCandidate]] = []
    hatch_counts: Counter[str] = Counter()

    for row in raw_rows:
        parsed = _stage_single_row(mconn, row, muse_reg_dir, now_iso)
        if parsed is None:
            continue
        seq_order, tier, hatch_tok, cand = parsed
        hatch_counts[hatch_tok] += 1
        if cand.email in seen.labels or cand.email in sold_or_resv:
            continue
        prio = _candidate_priority(cand.email, tier, avail_emails)
        staged.append((prio, seq_order, cand))

    mconn.commit()
    staged.sort(key=lambda entry: (entry[0], entry[1]))
    return [
        cand
        for _, _, cand in staged
        if hatch_counts[cand.hatch_tok] == 1 and cand.hatch_tok not in seen.hatch_tokens
    ]


def _probe_candidate_batch(
    batch: list[_PoolCandidate],
    ctx: _ReplenishContext,
) -> list[AccountCheckResult]:
    def _run_one(idx_and_cand: tuple[int, _PoolCandidate]) -> AccountCheckResult:
        idx, cand = idx_and_cand
        probe_cand = {
            "id": f"probe-{idx}",
            "label": cand.email,
            "base_url": "https://muse.ai",
            "cookie": cand.cookie,
            "proxy_url": _build_account_proxy(ctx.proxy_url, 900 + idx),
            "enabled": True,
        }
        return ctx.verify_fn(probe_cand, fallback_proxies=ctx.fallback_proxies)

    indexed = list(enumerate(batch, 1))
    if len(indexed) <= 1:
        return [_run_one(x) for x in indexed]
    with ThreadPoolExecutor(max_workers=min(8, len(indexed)), thread_name_prefix="muse-pool-add") as pool:
        return list(pool.map(_run_one, indexed))


def _resolve_replenish_threshold(target_active: int, min_active: int | None) -> int:
    if min_active is not None:
        return min_active
    if target_active <= 3:
        return 1
    return max(1, target_active - 1)


def _build_seen_set(accounts: list[dict[str, Any]], results: list[AccountCheckResult]) -> _PoolSeenSet:
    ids = {str(a.get("id") or "").strip() for a in accounts if str(a.get("id") or "").strip()}
    labels = {str(a.get("label") or "").strip().lower() for a in accounts}
    hatch_tokens = {
        tok
        for a in accounts
        if (tok := extract_hatch_sess_token(str(a.get("cookie") or "")))
    }
    vm_ids = {
        vm
        for r in results
        if (vm := str(r.vm_id or "").strip()) and is_valid_vm_id(vm)
    } | {
        vm
        for a in accounts
        if (vm := str(a.get("vm_id") or "").strip()) and is_valid_vm_id(vm)
    }
    return _PoolSeenSet(ids=ids, labels=labels, hatch_tokens=hatch_tokens, vm_ids=vm_ids)


def _commit_verified_candidate(
    mconn: sqlite3.Connection,
    cand: _PoolCandidate,
    res: AccountCheckResult,
    ctx: _ReplenishContext,
    cursor_idx: int,
) -> int:
    acc_id, slot_idx = _next_available_account_id(ctx.seen.ids, cursor_idx)
    res.account_id = acc_id
    ctx.accounts.append(
        {
            "id": acc_id,
            "label": cand.email,
            "base_url": "https://muse.ai",
            "cookie": cand.cookie,
            "proxy_url": _build_account_proxy(ctx.proxy_url, slot_idx),
            "vm_id": res.vm_id,
            "ws_url": res.ws_url or f"wss://{res.vm_id}.metaaivm.com/",
            "access_token": "",
            "notary_token": res.notary_token or "",
            "enabled": True,
        }
    )
    ctx.results.append(res)
    ctx.seen.ids.add(acc_id)
    ctx.seen.labels.add(cand.email)
    ctx.seen.hatch_tokens.add(cand.hatch_tok)
    ctx.seen.vm_ids.add(res.vm_id)
    try:
        _mark_imported_to_gateway(mconn, cand, ctx.now_iso)
    except sqlite3.Error:
        pass
    if cand.email in ctx.avail_emails and ctx.shop_db.is_file():
        reserve_1b_for_studio(cand.email, shop_db=ctx.shop_db, state_dir=ctx.state_dir)
    return slot_idx + 1


def _query_raw_1b_2b_rows(mconn: sqlite3.Connection) -> list[_RawAccountTuple]:
    rows = mconn.execute(
        "SELECT seq_order, genro_email, invite_code, token_tier, invite_redeemed, "
        "ready_for_invite, payload_json FROM accounts "
        "WHERE status='SUCCESS' "
        "AND invite_redeemed=1 "
        "AND ready_for_invite=0 "
        "AND TRIM(COALESCE(invite_code, '')) != '' "
        "AND UPPER(TRIM(COALESCE(token_tier, ''))) IN ('1B', '2B') "
        "AND cookie_expired=0 "
        "AND has_profile_file=1 "
        "ORDER BY seq_order ASC LIMIT 600"
    ).fetchall()
    return [
        (
            int(r[0] or 0),
            str(r[1] or ""),
            str(r[2] or ""),
            str(r[3] or ""),
            int(r[4] or 0),
            int(r[5] or 0),
            str(r[6] or "{}"),
        )
        for r in rows
    ]


def _resolve_default_proxy_url(cfg_data: Mapping[str, Any], accounts: list[dict[str, Any]]) -> str:
    for acc in accounts:
        pu = str(acc.get("proxy_url") or "").strip()
        if pu:
            return pu
    return str(cfg_data.get("museai_proxy_url") or "").strip()


def _record_dead_probe_if_permanent(
    mconn: sqlite3.Connection,
    cand: _PoolCandidate,
    res: AccountCheckResult,
    now_iso: str,
) -> None:
    if res.active or not is_permanent_cookie_failure(res.reason):
        return
    try:
        _mark_cookie_expired_row(mconn, cand.email, cand.item, cand.details, res.reason, now_iso)
        mconn.commit()
    except sqlite3.Error:
        pass


def _drain_verified_batches(
    mconn: sqlite3.Connection,
    candidates: list[_PoolCandidate],
    needed: int,
    ctx: _ReplenishContext,
) -> list[str]:
    added_labels: list[str] = []
    cursor_idx = 1
    probed = 0
    max_probes = max(24, needed * 4)
    pos = 0

    while len(added_labels) < needed and probed < max_probes and pos < len(candidates):
        batch_sz = min(8, max_probes - probed, max(1, (needed - len(added_labels)) + 2), len(candidates) - pos)
        batch = candidates[pos : pos + batch_sz]
        pos += batch_sz
        probed += len(batch)
        for cand, res in zip(batch, _probe_candidate_batch(batch, ctx)):
            if not (res.active and is_valid_vm_id(res.vm_id)):
                _record_dead_probe_if_permanent(mconn, cand, res, ctx.now_iso)
                continue
            if len(added_labels) >= needed or res.vm_id in ctx.seen.vm_ids:
                continue
            cursor_idx = _commit_verified_candidate(mconn, cand, res, ctx, cursor_idx)
            added_labels.append(cand.email)
    return added_labels


def replenish_old_1b_2b_studio_pool(
    *,
    cfg_data: dict[str, Any],
    accounts: list[dict[str, Any]],
    results: list[AccountCheckResult],
    muse_reg_dir: Path | None,
    fallback_proxies: list[str],
    state_dir: Path,
    target_active: int = 3,
    max_add_per_run: int = 2,
    min_active: int | None = None,
    shop_db: Path = DEFAULT_SHOP_DB_PATH,
    verify_fn: Callable[..., AccountCheckResult] = verify_account_status,
) -> list[str]:
    """Pull verified OLD 1B or 2B accounts (`seq_order ASC`) with saved profile cookies into Studio pool."""
    active_cnt = sum(1 for r in results if r.active)
    threshold = _resolve_replenish_threshold(target_active, min_active)
    if active_cnt > threshold or active_cnt >= target_active or muse_reg_dir is None:
        return []
    muse_db = muse_reg_dir / "cache" / "muse_state.db"
    if not muse_db.is_file():
        return []

    needed = min(max_add_per_run, max(1, target_active - active_cnt))
    sold_or_resv, avail_emails = _load_shop_inventory_sets(shop_db)
    ctx = _ReplenishContext(
        accounts=accounts,
        results=results,
        seen=_build_seen_set(accounts, results),
        proxy_url=_resolve_default_proxy_url(cfg_data, accounts),
        fallback_proxies=fallback_proxies,
        avail_emails=avail_emails,
        shop_db=shop_db,
        state_dir=state_dir,
        now_iso=datetime.now(timezone.utc).isoformat(),
        verify_fn=verify_fn,
    )

    try:
        with closing(sqlite3.connect(muse_db.resolve(), timeout=5.0)) as mconn:
            candidates = _prepare_unique_old_candidates(
                mconn, _query_raw_1b_2b_rows(mconn), muse_reg_dir, avail_emails, sold_or_resv, ctx.seen, ctx.now_iso
            )
            return _drain_verified_batches(mconn, candidates, needed, ctx)
    except (sqlite3.Error, OSError):
        return []
