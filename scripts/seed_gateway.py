#!/usr/bin/env python3
"""
Gateway Configuration & Database Seeder
========================================
Applies provider configurations from `gateway_config.json`, `.env`, and CLI
into SQLite storage (`gateway.db`). Updates the current active database
non-destructively with dual settings (`gateway_config` and `muse_config`).

Features:
- Preserves all provider credentials (Muse, Jev, OpenRouter, Custom Modules).
- Dual configuration persistence: updates `gateway_config` and `muse_config`.
- Discovers and merges `.env` variables (e.g. GW_MUSEAI_COOKIE, GW_STATE_DIR).
- Supports CLI overrides (`--set KEY=VALUE`) and inspection (`--show`).
- Idempotent: safe to run repeatedly across deployments or updates.
"""

import base64
import hashlib
import json
import os
import sqlite3
import sys
import uuid
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

DEFAULT_STATE_DIR = ".gw_state"
DEFAULT_DB_PATH = f"{DEFAULT_STATE_DIR}/gateway.db"
DEFAULT_CONFIG_PATH = "gateway_config.json"
ENCRYPTED_PREFIX = "enc:v1:"


def load_env_vars(env_path: Optional[Path] = None) -> Dict[str, str]:
    """Parses environment variables from .env file safely."""
    path = env_path or Path(".env")
    env_vars: Dict[str, str] = {}
    if not path.is_file():
        return env_vars

    try:
        content = path.read_text(encoding="utf-8")
        for line in content.splitlines():
            line = line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            k, v = line.split("=", 1)
            k = k.strip()
            v = v.strip().strip('"').strip("'")
            if k:
                env_vars[k] = v
    except Exception as e:
        print(f"[SEEDER] Warning: Failed to parse {path}: {e}")
    return env_vars


def safe_resolve_sqlite_path(raw_path: str) -> Path:
    """Sanitizes and resolves a SQLite database path safely."""
    cleaned = raw_path.strip()
    if cleaned.startswith("sqlite://"):
        cleaned = cleaned[9:]
    elif cleaned.startswith("sqlite:"):
        cleaned = cleaned[7:]

    if "?" in cleaned or "\0" in cleaned:
        cleaned = cleaned.split("?")[0].replace("\0", "")

    resolved = Path(cleaned).expanduser().resolve()
    if resolved.parent:
        resolved.parent.mkdir(parents=True, exist_ok=True)
    return resolved


def protect_credential(secret: str, encryption_key: str) -> str:
    """Protects a credential at rest with AES-GCM envelope if key is provided."""
    if not secret or secret.startswith(ENCRYPTED_PREFIX) or not encryption_key:
        return secret

    try:
        from cryptography.hazmat.primitives.ciphers.aead import AESGCM
        key_bytes = hashlib.sha256(encryption_key.encode("utf-8")).digest()
        aesgcm = AESGCM(key_bytes)
        nonce = os.urandom(12)
        ciphertext = aesgcm.encrypt(nonce, secret.encode("utf-8"), None)
        nonce_b64 = base64.b64encode(nonce).decode("ascii")
        payload_b64 = base64.b64encode(ciphertext).decode("ascii")
        return f"{ENCRYPTED_PREFIX}{nonce_b64}:{payload_b64}"
    except ImportError:
        raise RuntimeError("The 'cryptography' library is required to encrypt secrets compatible with toolcase-gateway.")


def unprotect_credential(stored: str, encryption_key: str) -> str:
    """Decrypts a credential protected with AES-GCM envelope if key is provided."""
    if not stored or not stored.startswith(ENCRYPTED_PREFIX) or not encryption_key:
        return stored

    parts = stored.split(":")
    if len(parts) != 4 or parts[0] != "enc" or parts[1] != "v1":
        return stored

    try:
        from cryptography.hazmat.primitives.ciphers.aead import AESGCM
        nonce_bytes = base64.b64decode(parts[2])
        payload_bytes = base64.b64decode(parts[3])
        if len(nonce_bytes) != 12:
            return stored
        key_bytes = hashlib.sha256(encryption_key.encode("utf-8")).digest()
        aesgcm = AESGCM(key_bytes)
        decrypted = aesgcm.decrypt(nonce_bytes, payload_bytes, None)
        return decrypted.decode("utf-8")
    except Exception:
        return stored


def init_schema(conn: sqlite3.Connection):
    """Initializes WAL pragmas and schema if not present."""
    conn.execute("PRAGMA journal_mode = WAL;")
    conn.execute("PRAGMA synchronous = NORMAL;")
    conn.execute("PRAGMA busy_timeout = 5000;")
    conn.execute("PRAGMA foreign_keys = ON;")
    with conn:
        conn.executescript("""
            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );

            CREATE TABLE IF NOT EXISTS accounts (
                id TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                key TEXT NOT NULL,
                label TEXT,
                is_active INTEGER NOT NULL DEFAULT 1,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );

            CREATE TABLE IF NOT EXISTS modules (
                id TEXT PRIMARY KEY,
                namespace TEXT NOT NULL UNIQUE,
                name TEXT NOT NULL,
                manifest_json TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
            );

            CREATE INDEX IF NOT EXISTS idx_accounts_provider ON accounts(provider);
            CREATE INDEX IF NOT EXISTS idx_modules_namespace ON modules(namespace);
        """)


def seed_system_catalog_modules(conn: sqlite3.Connection):
    """Seeds default system catalog modules into SQLite modules table."""
    catalog_modules = [
        {
            "id": "cohere",
            "name": "Cohere Command R+",
            "namespace": "/custom/cohere",
            "manifest": {
                "id": "cohere",
                "name": "Cohere Command R+",
                "version": "1.0.0",
                "namespace": "/custom/cohere",
                "entrypoint": "python3 adapter.py",
                "protocol": "stdio-stream",
                "capabilities": ["chat_completions"],
            },
        },
        {
            "id": "suite-test",
            "name": "Suite Provider Group",
            "namespace": "/custom/suite-test",
            "manifest": {
                "id": "suite-test",
                "name": "Suite Provider Group",
                "version": "1.0.0",
                "namespace": "/custom/suite-test",
                "entrypoint": "python3 adapter.py",
                "protocol": "stdio-stream",
                "capabilities": ["chat_completions", "vision", "models"],
                "group": {
                    "enabled": True,
                    "providers": [
                        {"id": "chat", "name": "Chat Provider", "subpath": "/chat", "capabilities": ["chat_completions"]},
                        {"id": "vision", "name": "Vision Provider", "subpath": "/vision", "capabilities": ["vision"]},
                    ],
                },
            },
        },
    ]

    with conn:
        for m in catalog_modules:
            manifest_str = json.dumps(m["manifest"], indent=2)
            conn.execute("""
                INSERT INTO modules (id, namespace, name, manifest_json, enabled, updated_at)
                VALUES (?, ?, ?, ?, 1, CURRENT_TIMESTAMP)
                ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    namespace = excluded.namespace,
                    manifest_json = excluded.manifest_json,
                    updated_at = CURRENT_TIMESTAMP
            """, (m["id"], m["namespace"], m["name"], manifest_str))


def _merge_settings_env(
    data: dict,
    env_vars: Optional[Dict[str, str]] = None,
    overrides: Optional[Dict[str, Any]] = None,
) -> dict:
    env = env_vars or {}
    over = overrides or {}
    merged = dict(data)
    env_mappings = {
        "GW_MUSEAI_COOKIE": "museai_cookie",
        "GW_MUSEAI_WS_URL": "museai_ws_url",
        "GW_MUSEAI_BASE_URL": "museai_base_url",
        "GW_MUSE_APPROVAL_MODE": "muse_approval_mode",
        "GW_TARGET_HOST": "target_host",
        "GW_TARGET_PORT": "target_port",
        "GW_IO_TIMEOUT_SECS": "io_timeout_secs",
        "MUSE_LIVE_VIDEO_PROMPT": "default_video_prompt",
        "GW_MUSEAI_AUTO_CLEANUP_THREADS": "museai_auto_cleanup_threads",
        "GW_MUSEAI_THREAD_RETENTION_SECS": "museai_thread_retention_secs",
        "GW_MUSEAI_CLEANUP_INTERVAL_SECS": "museai_cleanup_interval_secs",
    }
    for env_k, cfg_k in env_mappings.items():
        if env.get(env_k):
            merged[cfg_k] = env[env_k]
    merged.update(over)
    return merged


def _first_truthy(data: dict, *keys: str, default: Any = None) -> Any:
    for key in keys:
        val = data.get(key)
        if val:
            return val
    return default


def _parse_bool(val: Any, default: bool = True) -> bool:
    if val is None:
        return default
    if isinstance(val, bool):
        return val
    return str(val).strip().lower() in ("true", "1", "yes")


def _build_muse_payload(merged: dict) -> dict:
    return {
        "base_url": _first_truthy(merged, "museai_base_url", "base_url", default="https://muse.ai"),
        "ws_url": _first_truthy(merged, "museai_ws_url", "ws_url", default="wss://hatch.metaaivm.com/v1/noise"),
        "vm_id": _first_truthy(merged, "museai_vm_id", "vm_id", default=""),
        "access_token": _first_truthy(merged, "museai_access_token", "access_token", default=""),
        "notary_token": _first_truthy(merged, "museai_notary_token", "notary_token", default=""),
        "cookie": _first_truthy(merged, "museai_cookie", "cookie", default=""),
        "default_video_prompt": _first_truthy(merged, "default_video_prompt", default=""),
        "approval_mode": _first_truthy(merged, "muse_approval_mode", "approval_mode", default="on"),
        "allowed_destinations": _first_truthy(merged, "muse_approval_allowed_destinations", default=["muse.ai"]),
        "allowed_types": _first_truthy(merged, "muse_approval_allowed_types", default=["network"]),
        "timeout_secs": int(_first_truthy(merged, "muse_approval_timeout_secs", "timeout_secs", default=30)),
        "auto_cleanup_threads": _parse_bool(merged.get("museai_auto_cleanup_threads"), default=True),
        "thread_retention_secs": int(_first_truthy(merged, "museai_thread_retention_secs", default=172800)),
        "cleanup_interval_secs": int(_first_truthy(merged, "museai_cleanup_interval_secs", default=300)),
    }


def _build_gw_payload(merged: dict) -> dict:
    excluded = {"jev_accounts", "jev_openrouter_accounts", "personal_modules"}
    return {k: v for k, v in merged.items() if k not in excluded and v is not None}


def apply_settings(
    conn: sqlite3.Connection,
    data: dict,
    env_vars: Optional[Dict[str, str]] = None,
    overrides: Optional[Dict[str, Any]] = None,
):
    """Extracts, merges env vars, and persists gateway_config and muse_config."""
    merged = _merge_settings_env(data, env_vars, overrides)
    gw_payload = _build_gw_payload(merged)
    muse_payload = _build_muse_payload(merged)

    with conn:
        conn.execute("""
            INSERT INTO settings (key, value, updated_at)
            VALUES ('gateway_config', ?, CURRENT_TIMESTAMP)
            ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = CURRENT_TIMESTAMP
        """, (json.dumps(gw_payload, indent=2),))

        conn.execute("""
            INSERT INTO settings (key, value, updated_at)
            VALUES ('muse_config', ?, CURRENT_TIMESTAMP)
            ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = CURRENT_TIMESTAMP
        """, (json.dumps(muse_payload, indent=2),))

    print(f"[SEEDER] -> Updated 'gateway_config' ({len(gw_payload)} keys) and 'muse_config' ({len(muse_payload)} keys).")


def _extract_account_key(acc: dict) -> str:
    """Extracts raw secret from account dictionary."""
    for key_name in ("api_key", "cookie", "key"):
        val = (acc.get(key_name) or "").strip()
        if val:
            return val
    return ""


def _find_matching_account_id(
    conn: sqlite3.Connection, provider: str, raw_key: str, enc_key: str
) -> Tuple[Optional[str], int]:
    """Finds existing account ID matching raw_key, and counts undecryptable accounts."""
    cur = conn.cursor()
    cur.execute("SELECT id, key FROM accounts WHERE provider = ?", (provider,))
    undecryptable = 0
    target_plain = unprotect_credential(raw_key, enc_key) if raw_key.startswith(ENCRYPTED_PREFIX) else raw_key
    for existing_id, existing_key in cur.fetchall():
        if existing_key == raw_key:
            return existing_id, undecryptable
        plain = unprotect_credential(existing_key, enc_key)
        if plain == target_plain:
            return existing_id, undecryptable
        if plain == existing_key and existing_key.startswith(ENCRYPTED_PREFIX):
            undecryptable += 1
    return None, undecryptable


def _resolve_account_id(
    conn: sqlite3.Connection, provider: str, acc: dict, raw_key: str, enc_key: str
) -> str:
    """Resolves existing account ID or generates a new unique ID."""
    explicit_id = acc.get("id")
    if explicit_id:
        return explicit_id

    existing_id, undecryptable = _find_matching_account_id(conn, provider, raw_key, enc_key)
    if existing_id:
        return existing_id

    generated_id = f"{provider}_{uuid.uuid4().hex[:12]}"
    if undecryptable > 0:
        print(
            f"[SEEDER] WARNING: {undecryptable} {provider} account(s) could not be decrypted with current key; generated new ID '{generated_id}'."
        )
    return generated_id


def apply_accounts(conn: sqlite3.Connection, provider: str, accounts: list, enc_key: str):
    """Extracts and persists provider accounts."""
    count = 0
    with conn:
        for acc in accounts:
            raw_key = _extract_account_key(acc)
            if not raw_key:
                continue
            acc_id = _resolve_account_id(conn, provider, acc, raw_key, enc_key)
            prot_key = protect_credential(raw_key, enc_key)
            label = acc.get("label", f"{provider}-account")
            conn.execute("""
                INSERT INTO accounts (id, provider, key, label, is_active, updated_at)
                VALUES (?, ?, ?, ?, 1, CURRENT_TIMESTAMP)
                ON CONFLICT(id) DO UPDATE SET
                    key = excluded.key, label = excluded.label, updated_at = CURRENT_TIMESTAMP
            """, (acc_id, provider, prot_key, label))
            count += 1
    if count > 0:
        print(f"[SEEDER] -> Seeded {count} {provider} provider accounts.")


def apply_personal_modules(conn: sqlite3.Connection, modules: list):
    """Extracts and persists personal module configurations."""
    count = 0
    with conn:
        for mod in modules:
            mod_id = mod.get("id")
            mod_ns = mod.get("namespace")
            mod_name = mod.get("name", mod_id)
            if not mod_id or not mod_ns:
                continue
            conn.execute("""
                INSERT INTO modules (id, namespace, name, manifest_json, enabled, updated_at)
                VALUES (?, ?, ?, ?, 1, CURRENT_TIMESTAMP)
                ON CONFLICT(id) DO UPDATE SET
                    namespace = excluded.namespace, name = excluded.name,
                    manifest_json = excluded.manifest_json, updated_at = CURRENT_TIMESTAMP
            """, (mod_id, mod_ns, mod_name, json.dumps(mod, indent=2)))
            count += 1
    if count > 0:
        print(f"[SEEDER] -> Seeded {count} personal modules.")


def show_current_settings(conn: sqlite3.Connection):
    """Prints current active database settings without modification."""
    cur = conn.cursor()
    cur.execute("SELECT key, value, updated_at FROM settings ORDER BY key ASC")
    rows = cur.fetchall()
    print("\n[ACTIVE DATABASE SETTINGS]")
    if not rows:
        print("  (No settings found)")
    for key, val, upd in rows:
        print(f"\n--- Setting Key: '{key}' (Updated: {upd}) ---")
        try:
            parsed = json.loads(val)
            print(json.dumps(parsed, indent=2))
        except Exception:
            print(val)

    cur.execute("SELECT COUNT(*), provider FROM accounts GROUP BY provider")
    accs = cur.fetchall()
    print("\n[ACTIVE ACCOUNTS SUMMARY]")
    for count, prov in accs:
        print(f"  Provider '{prov}': {count} accounts")

    cur.execute("SELECT COUNT(*) FROM modules")
    mod_count = cur.fetchone()[0]
    print(f"\n[ACTIVE MODULES] Total modules: {mod_count}\n")


def seed_from_gateway_config(
    conn: sqlite3.Connection,
    config_path: str,
    enc_key: str,
    env_vars: Optional[Dict[str, str]] = None,
    overrides: Optional[Dict[str, Any]] = None,
):
    """Reads provider config from gateway_config.json and updates SQLite storage."""
    cfg_file = Path(config_path)
    data: Dict[str, Any] = {}
    if cfg_file.is_file():
        try:
            with open(cfg_file, "r", encoding="utf-8") as f:
                data = json.load(f)
            print(f"[SEEDER] Read base configuration from {config_path}")
        except Exception as e:
            print(f"[SEEDER] Warning: Failed to parse {config_path}: {e}")
    else:
        print(f"[SEEDER] Note: {config_path} not found. Relying on environment variables and defaults.")

    apply_settings(conn, data, env_vars=env_vars, overrides=overrides)
    apply_accounts(conn, "jev", data.get("jev_accounts") or [], enc_key)
    apply_accounts(conn, "openrouter", data.get("jev_openrouter_accounts") or [], enc_key)
    apply_personal_modules(conn, data.get("personal_modules") or [])


def resolve_encryption_key(auto_generate: bool, env_vars: Optional[Dict[str, str]] = None) -> str:
    """Resolves existing encryption key or optionally auto-generates one into .env."""
    key = os.environ.get("GW_ENCRYPTION_KEY", "").strip()
    if key:
        return key

    vars_dict = env_vars or load_env_vars()
    if vars_dict.get("GW_ENCRYPTION_KEY"):
        return vars_dict["GW_ENCRYPTION_KEY"]

    if auto_generate:
        import secrets
        new_key = secrets.token_hex(32)
        env_path = Path(".env")
        try:
            fd = os.open(str(env_path), os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
            with os.fdopen(fd, "a", encoding="utf-8") as f:
                f.write(f"\n# Auto-generated storage encryption key\nGW_ENCRYPTION_KEY={new_key}\n")
                f.flush()
                os.fsync(f.fileno())
            print(f"[SECURITY] Generated new GW_ENCRYPTION_KEY and saved to {env_path}")
            return new_key
        except Exception as e:
            print(f"[SECURITY] Warning: Could not write key to {env_path}: {e}")

    return ""


def resolve_database_path(cli_db: Optional[str] = None, env_vars: Optional[Dict[str, str]] = None) -> str:
    """Resolves the active database path prioritizing CLI, env, .env, and state dir."""
    if cli_db:
        return cli_db

    vars_dict = env_vars or load_env_vars()
    for env_key in ("DATABASE_URL", "GW_DATABASE_URL"):
        val = os.environ.get(env_key) or vars_dict.get(env_key)
        if val:
            return val

    state_dir = os.environ.get("GW_STATE_DIR") or vars_dict.get("GW_STATE_DIR") or DEFAULT_STATE_DIR
    return f"{state_dir}/gateway.db"


def _parse_key_value(raw: str) -> Tuple[str, str]:
    """Splits a key-value assignment string, defaulting value to 'true'."""
    if "=" in raw:
        k, v = raw.split("=", 1)
        return k.strip(), v.strip()
    return raw.strip(), "true"


def _extract_overrides_and_positionals(args: List[str]) -> Tuple[Dict[str, Any], List[str]]:
    """Separates --set overrides from positional arguments."""
    overrides: Dict[str, Any] = {}
    pos_args: List[str] = []
    i = 0
    while i < len(args):
        arg = args[i]
        if arg == "--set" and i + 1 < len(args):
            k, v = _parse_key_value(args[i + 1])
            overrides[k] = v
            i += 2
            continue
        if arg.startswith("--set="):
            k, v = _parse_key_value(arg[6:])
            overrides[k] = v
            i += 1
            continue
        pos_args.append(arg)
        i += 1
    return overrides, pos_args


def _resolve_cli_config_path(cli_cfg: Optional[str], env_vars: Dict[str, str]) -> str:
    """Resolves config path prioritizing CLI argument, environment, and defaults."""
    if cli_cfg:
        return cli_cfg
    return os.environ.get("GW_CONFIG_FILE") or env_vars.get("GW_CONFIG_FILE") or DEFAULT_CONFIG_PATH


def parse_cli_args() -> Tuple[str, str, bool, bool, Dict[str, Any]]:
    """Parses CLI arguments safely and merges with .env configuration."""
    args = sys.argv[1:]
    auto_gen = "--generate-key" in args
    show_only = "--show" in args
    filtered = [a for a in args if a not in ("--generate-key", "--show")]

    overrides, pos_args = _extract_overrides_and_positionals(filtered)

    env_vars = load_env_vars()
    cli_db = pos_args[0] if pos_args else None
    cli_cfg = pos_args[1] if len(pos_args) > 1 else None

    db_arg = resolve_database_path(cli_db, env_vars)
    cfg_arg = _resolve_cli_config_path(cli_cfg, env_vars)

    return db_arg, cfg_arg, auto_gen, show_only, overrides


def main():
    raw_db, raw_cfg, auto_gen, show_only, overrides = parse_cli_args()
    env_vars = load_env_vars()
    db_path = safe_resolve_sqlite_path(raw_db)
    enc_key = resolve_encryption_key(auto_gen, env_vars)

    print("==================================================")
    print(" toolcase-gateway: Flow & Database Seeder")
    print("==================================================")
    print(f"[*] Target SQLite Database: {db_path}")
    print(f"[*] Gateway Config File   : {raw_cfg}")
    if enc_key:
        print("[*] Credential Protection: ENABLED (Authenticated Envelope)")
    else:
        print("[*] Credential Protection: Standard Plaintext (use --generate-key to enable)")

    conn = sqlite3.connect(str(db_path), timeout=5.0, uri=False)
    try:
        init_schema(conn)
        if show_only:
            show_current_settings(conn)
            return

        seed_system_catalog_modules(conn)
        seed_from_gateway_config(conn, raw_cfg, enc_key, env_vars=env_vars, overrides=overrides)
        print("[+] Seeding and database update completed successfully.")
    finally:
        conn.close()


if __name__ == "__main__":
    main()
