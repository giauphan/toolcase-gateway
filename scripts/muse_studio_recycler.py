"""Cohesive 7-day recycle & shop.db Studio isolation manager for 1B/2B Muse accounts.

Lifecycle:
  1. Borrowed from shop.db AVAILABLE -> marked RESERVED under dedicated STUDIO_RESERVE_SENTINEL
     ('9999-12-29T23:59:59', isolated from shopbot's '9999-12-31T23:59:59' 4B/30B upgrade lock).
  2. Any SOLD or order-attached row in shop.db (email, swapped_to_email, credentials hatch_sess,
     or active orders.customer_input) is immediately identified for eviction and purged from
     the recycle ledger and .gw_state/threads/.
  3. After 7 full days in COOLDOWN_7D, recycler restores unsold RESERVED rows back to AVAILABLE.
"""

from __future__ import annotations

from collections.abc import Iterable, Iterator
from contextlib import closing, contextmanager
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import re
import sqlite3
import tempfile
from typing import Any

RECYCLE_COOLDOWN_DAYS = 7
LEDGER_FILENAME = "studio_recycled_1b.json"
STUDIO_RESERVE_SENTINEL = "9999-12-29T23:59:59"
LEGACY_UPGRADE_SENTINEL = "9999-12-31T23:59:59"
_HATCH_SESS_RE = re.compile(r"(?:^|;\s*)hatch_sess=([^;\s]+)")


def extract_hatch_sess_from_text(raw_text: str) -> str:
    match = _HATCH_SESS_RE.search(raw_text or "")
    return match.group(1).strip() if match else ""


@contextmanager
def open_wal_sqlite(db_path: Path, *, query_only: bool = False, timeout_s: float = 5.0) -> Iterator[sqlite3.Connection]:
    conn = sqlite3.connect(db_path.resolve(), timeout=timeout_s, isolation_level=None)
    try:
        conn.execute(f"PRAGMA busy_timeout = {int(timeout_s * 1000)};")
        if query_only:
            conn.execute("PRAGMA query_only = ON;")
        else:
            conn.execute("PRAGMA journal_mode = WAL;")
            conn.execute("PRAGMA synchronous = NORMAL;")
            conn.execute("PRAGMA foreign_keys = ON;")
        yield conn
    finally:
        conn.close()


@contextmanager
def begin_immediate(conn: sqlite3.Connection) -> Iterator[sqlite3.Connection]:
    conn.execute("BEGIN IMMEDIATE;")
    try:
        yield conn
        conn.execute("COMMIT;")
    except BaseException:
        if conn.in_transaction:
            conn.execute("ROLLBACK;")
        raise


def _load_ledger(ledger_path: Path) -> dict[str, dict[str, Any]]:
    if not ledger_path.exists():
        return {}
    try:
        data = json.loads(ledger_path.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except (ValueError, OSError):
        return {}


def _save_ledger(ledger_path: Path, data: dict[str, dict[str, Any]]) -> None:
    ledger_path.parent.mkdir(parents=True, exist_ok=True)
    payload = json.dumps(data, indent=2) + "\n"
    fd, tmp_name = tempfile.mkstemp(prefix=f".{ledger_path.name}.", dir=str(ledger_path.parent))
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(payload)
            fh.flush()
            os.fsync(fh.fileno())
        os.chmod(tmp_name, 0o600)
        os.replace(tmp_name, ledger_path)
    finally:
        if os.path.exists(tmp_name):
            try:
                os.unlink(tmp_name)
            except OSError:
                pass


def reserve_1b_for_studio(
    email: str,
    *,
    shop_db: Path,
    state_dir: Path,
    now: datetime | None = None,
) -> bool:
    """Atomically reserve an unsold AVAILABLE row in shop.db under 9999-12-29T23:59:59 and record it."""
    clean = (email or "").strip().lower()
    if not clean or not shop_db.exists():
        return False
    now_dt = now or datetime.now(timezone.utc)
    reserved = False
    try:
        with open_wal_sqlite(shop_db) as sc, begin_immediate(sc):
            cur = sc.execute(
                "UPDATE inventory SET status='RESERVED', reserved_until=? "
                "WHERE LOWER(email)=? AND status='AVAILABLE' AND order_id IS NULL",
                (STUDIO_RESERVE_SENTINEL, clean),
            )
            reserved = cur.rowcount > 0
    except (sqlite3.Error, OSError):
        return False
    if reserved:
        ledger_path = state_dir / LEDGER_FILENAME
        ledger = _load_ledger(ledger_path)
        ledger[clean] = {
            "email": clean,
            "status": "IN_STUDIO",
            "pulled_at": now_dt.isoformat(),
            "cooldown_until": None,
        }
        _save_ledger(ledger_path, ledger)
    return reserved


def ensure_studio_pool_reserved_in_shop(
    emails: Iterable[str],
    *,
    shop_db: Path,
    state_dir: Path | None = None,
    now: datetime | None = None,
) -> int:
    """Self-heal any unsold active Studio pool rows in shop.db to RESERVED (9999-12-29T23:59:59)."""
    clean_emails = sorted({(e or "").strip().lower() for e in emails if e and "@" in e})
    if not clean_emails or not shop_db.is_file():
        return 0
    now_dt = now or datetime.now(timezone.utc)
    locked: list[str] = []
    try:
        with open_wal_sqlite(shop_db) as sc, begin_immediate(sc):
            for em in clean_emails:
                cur = sc.execute(
                    "UPDATE inventory SET status='RESERVED', reserved_until=? "
                    "WHERE LOWER(email)=? AND order_id IS NULL "
                    "AND (status='AVAILABLE' OR (status='RESERVED' AND reserved_until=?))",
                    (STUDIO_RESERVE_SENTINEL, em, LEGACY_UPGRADE_SENTINEL),
                )
                if cur.rowcount > 0:
                    locked.append(em)
    except (sqlite3.Error, OSError):
        return 0
    if locked and state_dir is not None:
        ledger_path = state_dir / LEDGER_FILENAME
        ledger = _load_ledger(ledger_path)
        changed = False
        for em in locked:
            if em not in ledger:
                ledger[em] = {
                    "email": em,
                    "status": "IN_STUDIO",
                    "pulled_at": now_dt.isoformat(),
                    "cooldown_until": None,
                }
                changed = True
        if changed:
            _save_ledger(ledger_path, ledger)
    return len(locked)


def remove_from_recycle_ledger(
    emails: Iterable[str],
    *,
    state_dir: Path | None,
) -> int:
    """Remove sold or permanently evicted accounts from studio_recycled_1b.json."""
    if state_dir is None:
        return 0
    clean_emails = {(e or "").strip().lower() for e in emails if e and "@" in e}
    if not clean_emails:
        return 0
    ledger_path = state_dir / LEDGER_FILENAME
    ledger = _load_ledger(ledger_path)
    if not ledger:
        return 0
    removed = sum(1 for em in clean_emails if ledger.pop(em, None) is not None)
    if removed > 0:
        _save_ledger(ledger_path, ledger)
    return removed


def collect_active_order_emails(sc: sqlite3.Connection) -> set[str]:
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
        tok = extract_hatch_sess_from_text(cred_str)
        if tok:
            tokens.add(tok)
    return emails, tokens


def load_shop_sold_or_ordered_identities(shop_db: Path | None) -> tuple[set[str], set[str]]:
    """Return `(sold_emails, sold_hatch_tokens)` for all SOLD or order-attached rows in `shop.db`."""
    if shop_db is None or not shop_db.is_file():
        return set(), set()
    try:
        with open_wal_sqlite(shop_db, query_only=True) as sc:
            sold_emails, sold_tokens = _collect_sold_inventory_markers(sc)
            sold_emails.update(collect_active_order_emails(sc))
            return sold_emails, sold_tokens
    except (sqlite3.Error, OSError):
        return set(), set()


def purge_evicted_account_thread_files(state_dir: Path | None, evicted_ids: set[str]) -> int:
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


def mark_recycled_1b_cooldown(
    email: str,
    *,
    state_dir: Path,
    reason: str = "weekly_video_limit",
    cooldown_days: int = RECYCLE_COOLDOWN_DAYS,
    now: datetime | None = None,
) -> bool:
    """Park a borrowed account in 7-day cooldown after hitting weekly video limit."""
    clean = (email or "").strip().lower()
    ledger_path = state_dir / LEDGER_FILENAME
    ledger = _load_ledger(ledger_path)
    entry = ledger.get(clean)
    if not isinstance(entry, dict):
        return False
    now_dt = now or datetime.now(timezone.utc)
    entry["status"] = "COOLDOWN_7D"
    entry["reason"] = (reason or "weekly_video_limit")[:160]
    entry["cooldown_started_at"] = now_dt.isoformat()
    entry["cooldown_until"] = (now_dt + timedelta(days=max(1, int(cooldown_days)))).isoformat()
    ledger[clean] = entry
    _save_ledger(ledger_path, ledger)
    return True


def _is_cooldown_elapsed(entry: dict[str, Any], now_dt: datetime) -> bool:
    if entry.get("status") != "COOLDOWN_7D":
        return False
    raw_until = str(entry.get("cooldown_until") or "").strip()
    if not raw_until:
        return False
    try:
        until_dt = datetime.fromisoformat(raw_until)
    except ValueError:
        return False
    if until_dt.tzinfo is None:
        until_dt = until_dt.replace(tzinfo=timezone.utc)
    return now_dt >= until_dt


def reconcile_recycled_1b_returns(
    *,
    shop_db: Path,
    state_dir: Path,
    now: datetime | None = None,
) -> list[str]:
    """Return any COOLDOWN_7D accounts whose 7-day weekly limit window has elapsed back to shop AVAILABLE."""
    ledger_path = state_dir / LEDGER_FILENAME
    ledger = _load_ledger(ledger_path)
    if not ledger or not shop_db.exists():
        return []
    now_dt = now or datetime.now(timezone.utc)
    returned: list[str] = []
    changed = False
    try:
        with open_wal_sqlite(shop_db) as sc, begin_immediate(sc):
            for em, entry in list(ledger.items()):
                if not isinstance(entry, dict) or not _is_cooldown_elapsed(entry, now_dt):
                    continue
                cur = sc.execute(
                    "UPDATE inventory SET status='AVAILABLE', reserved_until=NULL "
                    "WHERE LOWER(email)=? AND status='RESERVED' AND order_id IS NULL "
                    "AND COALESCE(reserved_until, '') IN (?, '', ?)",
                    (em, STUDIO_RESERVE_SENTINEL, LEGACY_UPGRADE_SENTINEL),
                )
                if cur.rowcount > 0:
                    returned.append(em)
                ledger.pop(em, None)
                changed = True
    except (sqlite3.Error, OSError):
        return []
    if changed:
        _save_ledger(ledger_path, ledger)
    return returned
