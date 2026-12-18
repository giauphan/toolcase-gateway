"""Strict funded old 1B/2B eligibility filter, 0B eviction, and replenishment for Toolcase Gateway Studio pool.

Guarantees:
  - Blank 0B unredeemed accounts (invite_redeemed=0, empty invite_code, ready_for_invite=1, or 0B token markers,
    including phone-registered accounts) are NEVER added to `/muse-accounts` video & image workers.
  - High-tier / upgrading shop accounts (4B, 30B, 31B, UPGRADING_*, reserved_for_upgrade) and SOLD/RESERVED
    customer shop inventory are NEVER touched.
  - Only redeemed old 1B or 2B accounts (`seq_order ASC`) with saved `hatch_sess` cookies, strictly 1-to-1
    non-shared sessions, and verified live `vm_id`s are imported into Toolcase Gateway.
  - Any previously imported 0B / unredeemed account is automatically evicted from `museai_accounts` and, if
    healthy, restored back to `ready_for_invite=1, imported_to_shopbot=0` in `muse_state.db`.
"""

from __future__ import annotations

from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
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

from muse_studio_recycler import reserve_1b_for_studio  # noqa: E402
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


def extract_hatch_sess_token(cookie_header: str) -> str:
    """Extract raw `hatch_sess` token value from a Cookie header for deduplication."""
    match = _HATCH_SESS_RE.search(cookie_header or "")
    return match.group(1).strip() if match else ""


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


def _restore_or_retire_evicted_blank_row(
    mconn: sqlite3.Connection,
    email_low: str,
    row: sqlite3.Row,
    acc_entry: Mapping[str, Any],
) -> None:
    """Restore healthy mistakenly imported 0B blank accounts to ready_for_invite=1; retire dead cookies."""
    if int(row["invite_redeemed"] or 0) != 0 and str(row["invite_code"] or "").strip():
        return
    item, det = _parse_payload_details(row["payload_json"])
    if det.get("imported_target") != "toolcase_gateway":
        return
    det.pop("imported_target", None)
    det.pop("imported_at", None)
    was_enabled = acc_entry.get("enabled", True) is not False
    is_fresh = int(row["cookie_expired"] or 0) == 0
    if was_enabled and is_fresh:
        det["ready_for_invite_bot"] = True
        item["details"] = det
        mconn.execute(
            "UPDATE accounts SET ready_for_invite=1, imported_to_shopbot=0, payload_json=? "
            "WHERE LOWER(genro_email)=?",
            (json.dumps(item), email_low),
        )
    else:
        det["ready_for_invite_bot"] = False
        item["details"] = det
        mconn.execute(
            "UPDATE accounts SET ready_for_invite=0, cookie_expired=1, payload_json=? "
            "WHERE LOWER(genro_email)=?",
            (json.dumps(item), email_low),
        )


def evict_ineligible_studio_accounts(
    accounts: list[dict[str, Any]],
    *,
    muse_reg_dir: Path | None,
) -> tuple[list[dict[str, Any]], list[str], list[str]]:
    """Remove 0B/unredeemed or non-1B/2B accounts from Studio pool and reconcile `muse_state.db`."""
    if muse_reg_dir is None or not accounts:
        return list(accounts), [], []
    muse_db = muse_reg_dir / "cache" / "muse_state.db"
    if not muse_db.is_file():
        return list(accounts), [], []

    kept: list[dict[str, Any]] = []
    evicted_ids: list[str] = []
    evicted_labels: list[str] = []
    try:
        with closing(sqlite3.connect(muse_db.resolve(), timeout=5.0)) as mconn:
            mconn.row_factory = sqlite3.Row
            for acc in accounts:
                label = str(acc.get("label") or "").strip()
                acc_id = str(acc.get("id") or "").strip()
                if "@" not in label:
                    kept.append(acc)
                    continue
                row = mconn.execute(
                    "SELECT invite_redeemed, ready_for_invite, invite_code, token_tier, "
                    "cookie_expired, payload_json FROM accounts WHERE LOWER(genro_email)=LOWER(?)",
                    (label,),
                ).fetchone()
                if row is None:
                    kept.append(acc)
                    continue
                _, det = _parse_payload_details(row["payload_json"])
                eligible, _ = is_funded_1b_2b_account(
                    invite_redeemed=row["invite_redeemed"],
                    ready_for_invite=0,
                    invite_code=row["invite_code"],
                    token_tier=row["token_tier"],
                    details=det,
                )
                if eligible:
                    kept.append(acc)
                    continue
                if acc_id:
                    evicted_ids.append(acc_id)
                evicted_labels.append(label.lower())
                _restore_or_retire_evicted_blank_row(mconn, label.lower(), row, acc)
            if evicted_labels:
                mconn.commit()
    except (sqlite3.Error, OSError):
        return list(accounts), [], []
    return kept, evicted_ids, evicted_labels


def _load_shop_inventory_sets(shop_db: Path) -> tuple[set[str], set[str]]:
    if not shop_db.is_file():
        return set(), set()
    try:
        with closing(sqlite3.connect(shop_db.resolve(), timeout=5.0)) as sc:
            sc.execute("PRAGMA query_only = ON")
            sold_or_resv = {
                (r[0] or "").strip().lower()
                for r in sc.execute(
                    "SELECT email FROM inventory WHERE status IN ('SOLD','RESERVED') AND email != ''"
                )
            }
            avail_emails = {
                (r[0] or "").strip().lower()
                for r in sc.execute(
                    "SELECT email FROM inventory WHERE status='AVAILABLE' AND email != ''"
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
        return f"{_LOOPBACK_HTTP_SCHEME}://residential~US~museacc{slot_idx}~muse~unmetered:{pg_pw}@127.0.0.1:3128"
    return template_proxy


def _next_available_account_id(existing_ids: set[str], start_idx: int) -> tuple[str, int]:
    idx = max(1, start_idx)
    while f"muse-acc-{idx}" in existing_ids:
        idx += 1
    return f"muse-acc-{idx}", idx


def _mark_imported_to_gateway(
    mconn: sqlite3.Connection,
    email_low: str,
    item: dict[str, Any],
    det: dict[str, Any],
    now_iso: str,
) -> None:
    det["imported_target"] = "toolcase_gateway"
    det["imported_at"] = now_iso
    det["ready_for_invite_bot"] = False
    item["details"] = det
    mconn.execute(
        "UPDATE accounts SET imported_to_shopbot=1, ready_for_invite=0, payload_json=? "
        "WHERE LOWER(genro_email)=?",
        (json.dumps(item), email_low),
    )
    mconn.commit()


def _prepare_unique_old_candidates(
    raw_rows: list[sqlite3.Row],
    muse_reg_dir: Path,
    avail_emails: set[str],
    sold_or_resv: set[str],
    existing_labels: set[str],
    existing_hatch: set[str],
) -> list[tuple[str, dict[str, Any], dict[str, Any], str, str]]:
    """Filter eligible 1B/2B rows and reject any cross-account shared `hatch_sess` cookies."""
    staged: list[tuple[int, int, str, dict[str, Any], dict[str, Any], str, str]] = []
    hatch_counts: Counter[str] = Counter()

    for row in raw_rows:
        ge = str(row["genro_email"] or "").strip().lower()
        if not ge:
            continue
        item, det = _parse_payload_details(row["payload_json"])
        eligible, _ = is_funded_1b_2b_account(
            invite_redeemed=row["invite_redeemed"],
            ready_for_invite=row["ready_for_invite"],
            invite_code=row["invite_code"],
            token_tier=row["token_tier"],
            details=det,
        )
        if not eligible:
            continue
        cookie = _load_saved_profile_cookie(item, muse_reg_dir)
        hatch_tok = extract_hatch_sess_token(cookie)
        if not cookie or not hatch_tok:
            continue
        hatch_counts[hatch_tok] += 1
        if ge in existing_labels or ge in sold_or_resv:
            continue
        tier = str(row["token_tier"] or "").strip().upper()
        priority = 0 if ge not in avail_emails else (1 if tier == "1B" else 2)
        staged.append((priority, int(row["seq_order"] or 0), ge, item, det, cookie, hatch_tok))

    staged.sort(key=lambda entry: (entry[0], entry[1]))
    return [
        (ge, item, det, cookie, hatch_tok)
        for _, _, ge, item, det, cookie, hatch_tok in staged
        if hatch_counts[hatch_tok] == 1 and hatch_tok not in existing_hatch
    ]


def _probe_candidate_batch(
    batch: list[tuple[str, dict[str, Any], dict[str, Any], str, str]],
    proxy_url: str,
    fallback_proxies: list[str],
    verify_fn: Callable[..., AccountCheckResult],
) -> list[AccountCheckResult]:
    def _run_one(idx_and_item: tuple[int, tuple[str, dict[str, Any], dict[str, Any], str, str]]) -> AccountCheckResult:
        idx, (ge, _, _, cookie, _) = idx_and_item
        probe_cand = {
            "id": f"probe-{idx}",
            "label": ge,
            "base_url": "https://muse.ai",
            "cookie": cookie,
            "proxy_url": _build_account_proxy(proxy_url, 900 + idx),
            "enabled": True,
        }
        return verify_fn(probe_cand, fallback_proxies=fallback_proxies)

    indexed = list(enumerate(batch, 1))
    if len(indexed) <= 1:
        return [_run_one(x) for x in indexed]
    with ThreadPoolExecutor(max_workers=min(8, len(indexed)), thread_name_prefix="muse-pool-add") as pool:
        return list(pool.map(_run_one, indexed))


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
    threshold = min_active if min_active is not None else (1 if target_active <= 3 else max(1, target_active - 1))
    if active_cnt > threshold or active_cnt >= target_active or muse_reg_dir is None:
        return []
    muse_db = muse_reg_dir / "cache" / "muse_state.db"
    if not muse_db.is_file():
        return []

    needed = min(max_add_per_run, max(1, target_active - active_cnt))
    existing_ids = {str(a.get("id") or "").strip() for a in accounts if str(a.get("id") or "").strip()}
    existing_labels = {str(a.get("label") or "").strip().lower() for a in accounts}
    existing_hatch = {
        tok
        for a in accounts
        if (tok := extract_hatch_sess_token(str(a.get("cookie") or "")))
    }
    existing_vms = {
        vm
        for r in results
        if (vm := str(r.vm_id or "").strip()) and is_valid_vm_id(vm)
    } | {
        vm
        for a in accounts
        if (vm := str(a.get("vm_id") or "").strip()) and is_valid_vm_id(vm)
    }

    proxy_url = next(
        (str(a.get("proxy_url") or "").strip() for a in accounts if str(a.get("proxy_url") or "").strip()),
        str(cfg_data.get("museai_proxy_url") or "").strip(),
    )
    sold_or_resv, avail_emails = _load_shop_inventory_sets(shop_db)

    added_labels: list[str] = []
    try:
        with closing(sqlite3.connect(muse_db.resolve(), timeout=5.0)) as mconn:
            mconn.row_factory = sqlite3.Row
            raw_rows = mconn.execute(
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

            candidates = _prepare_unique_old_candidates(
                raw_rows, muse_reg_dir, avail_emails, sold_or_resv, existing_labels, existing_hatch
            )
            cursor_idx = 1
            now_iso = datetime.now(timezone.utc).isoformat()
            probed = 0
            max_probes = max(24, needed * 4)
            pos = 0

            while len(added_labels) < needed and probed < max_probes and pos < len(candidates):
                rem_needed = needed - len(added_labels)
                batch_sz = min(8, max_probes - probed, max(1, rem_needed + 2), len(candidates) - pos)
                batch = candidates[pos : pos + batch_sz]
                pos += batch_sz
                probed += len(batch)

                probe_results = _probe_candidate_batch(batch, proxy_url, fallback_proxies, verify_fn)
                for (ge, item, det, cookie, hatch_tok), res in zip(batch, probe_results):
                    if len(added_labels) >= needed:
                        break
                    if not (res.active and is_valid_vm_id(res.vm_id)) or res.vm_id in existing_vms:
                        continue
                    acc_id, slot_idx = _next_available_account_id(existing_ids, cursor_idx)
                    res.account_id = acc_id
                    cand = {
                        "id": acc_id,
                        "label": ge,
                        "base_url": "https://muse.ai",
                        "cookie": cookie,
                        "proxy_url": _build_account_proxy(proxy_url, slot_idx),
                        "vm_id": res.vm_id,
                        "ws_url": res.ws_url or f"wss://{res.vm_id}.metaaivm.com/",
                        "access_token": "",
                        "notary_token": res.notary_token or "",
                        "enabled": True,
                    }
                    accounts.append(cand)
                    results.append(res)
                    existing_ids.add(acc_id)
                    existing_labels.add(ge)
                    existing_hatch.add(hatch_tok)
                    existing_vms.add(res.vm_id)
                    cursor_idx = slot_idx + 1
                    added_labels.append(ge)

                    try:
                        _mark_imported_to_gateway(mconn, ge, item, det, now_iso)
                    except sqlite3.Error:
                        pass
                    if ge in avail_emails and shop_db.is_file():
                        reserve_1b_for_studio(ge, shop_db=shop_db, state_dir=state_dir)
    except (sqlite3.Error, OSError):
        return added_labels

    return added_labels
