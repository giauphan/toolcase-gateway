"""Cohesive 7-day recycle manager for 1B/2B Muse accounts borrowed from shopbot into Studio pool.

Lifecycle:
  1. Borrowed from shop.db AVAILABLE -> marked RESERVED under dedicated STUDIO_RESERVE_SENTINEL
     ('9999-12-29T23:59:59', isolated from shopbot's '9999-12-31T23:59:59' 4B/30B upgrade lock).
  2. When weekly video limit hits (or account is retired from Studio), gateway auto-cleanup
     clears gateway-owned threads and recycler parks the account in COOLDOWN_7D for 7 full days.
  3. After 7 full days (weekly limit reset), recycler restores the shop.db row back to AVAILABLE.
"""

from __future__ import annotations

from collections.abc import Iterable
from contextlib import closing
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import sqlite3
from typing import Any

RECYCLE_COOLDOWN_DAYS = 7
LEDGER_FILENAME = "studio_recycled_1b.json"
STUDIO_RESERVE_SENTINEL = "9999-12-29T23:59:59"
LEGACY_UPGRADE_SENTINEL = "9999-12-31T23:59:59"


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
    tmp = ledger_path.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    os.chmod(tmp, 0o600)
    tmp.replace(ledger_path)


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
        with closing(sqlite3.connect(shop_db.resolve(), timeout=5.0)) as sc:
            cur = sc.execute(
                "UPDATE inventory SET status='RESERVED', reserved_until=? "
                "WHERE LOWER(email)=? AND status='AVAILABLE' AND order_id IS NULL",
                (STUDIO_RESERVE_SENTINEL, clean),
            )
            sc.commit()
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
        with closing(sqlite3.connect(shop_db.resolve(), timeout=5.0)) as sc:
            for em in clean_emails:
                cur = sc.execute(
                    "UPDATE inventory SET status='RESERVED', reserved_until=? "
                    "WHERE LOWER(email)=? AND order_id IS NULL "
                    "AND (status='AVAILABLE' OR (status='RESERVED' AND reserved_until=?))",
                    (STUDIO_RESERVE_SENTINEL, em, LEGACY_UPGRADE_SENTINEL),
                )
                if cur.rowcount > 0:
                    locked.append(em)
            if locked:
                sc.commit()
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
    removed = 0
    for em in clean_emails:
        if ledger.pop(em, None) is not None:
            removed += 1
    if removed > 0:
        _save_ledger(ledger_path, ledger)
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
        with closing(sqlite3.connect(shop_db.resolve(), timeout=5.0)) as sc:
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
            sc.commit()
    except (sqlite3.Error, OSError):
        return []
    if changed:
        _save_ledger(ledger_path, ledger)
    return returned
