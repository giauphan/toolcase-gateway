#!/usr/bin/env python3
"""Cross-repo strict security, media-integrity, zero-panic, and Clean Architecture CI gate for Muse-AI."""

from __future__ import annotations

import pathlib
import re
import sys
from typing import NoReturn

ROOT = pathlib.Path(__file__).resolve().parents[1]
HARD_LOC_LIMIT = 800
NO_REDIRECT_FN = "ureq_agent_no_redirect_with_timeout("
TAKE_PLUS_ONE = ".take(max_bytes.saturating_add(1))"

FORBIDDEN_PROD_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    (".unwrap()", re.compile(r"\.unwrap\s*\(")),
    (".expect()", re.compile(r"\.expect\s*\(")),
    ("panic!()", re.compile(r"\bpanic!\s*\(")),
    ("todo!()", re.compile(r"\btodo!\s*\(")),
    ("unimplemented!()", re.compile(r"\bunimplemented!\s*\(")),
)

# (relative_path, required_substrings, forbidden_substrings, error_message)
SECURITY_CONTRACT_RULES: tuple[tuple[str, tuple[str, ...], tuple[str, ...], str], ...] = (
    (
        "webhook.rs",
        ("max_redirects: 0", "http_status_as_error: false"),
        (),
        "webhook.rs must enforce max_redirects: 0 and http_status_as_error: false",
    ),
    (
        "transport.rs",
        (f"pub fn {NO_REDIRECT_FN}", "max_redirects: 0", "pub const DEFAULT_MUSE_WS_HEARTBEAT_SECS: u64 = 10;"),
        (),
        "transport.rs must expose ureq_agent_no_redirect_with_timeout (max_redirects: 0) and 10s WS heartbeat",
    ),
    (
        "image/service.rs",
        (NO_REDIRECT_FN, TAKE_PLUS_ONE, "> max_bytes"),
        (),
        "image/service.rs must enforce max_redirects=0 and .take(max_bytes + 1) truncation guard",
    ),
    (
        "video/multi_scene.rs",
        ("pub fn has_valid_mp4_ftyp_magic(", NO_REDIRECT_FN, TAKE_PLUS_ONE),
        (),
        "video/multi_scene.rs must validate ISO-BMFF ftyp MP4 magic bytes, max_redirects=0, and .take(max_bytes + 1)",
    ),
    (
        "video/media.rs",
        (NO_REDIRECT_FN, "saturating_add(1)"),
        (),
        "video/media.rs must enforce max_redirects=0 and +1 overflow check on attachment downloads",
    ),
    (
        "chat/media_sync.rs",
        ("pub fn process_deferred_media_frame(", "classify_chat_stream_reset(code, &reason)"),
        (),
        "chat/media_sync.rs must preserve ServiceFrameKind::Reset via classify_chat_stream_reset",
    ),
    (
        "video/multipart.rs",
        ('fields.remove("job_id")', 'fields.remove("id")'),
        ('fields.remove("job_id").or_else(|| fields.remove("id"))',),
        "video/multipart.rs must preserve distinct 'job_id' and 'id' fields",
    ),
)


def fail(msg: str) -> NoReturn:
    print(f"ERROR [verify_museai_invariants]: {msg}", file=sys.stderr)
    sys.exit(1)


def resolve_museai_root() -> tuple[pathlib.Path, bool]:
    standalone = ROOT / "modules" / "muse-ai" / "src" / "providers" / "museai"
    if standalone.is_dir():
        return standalone, True
    builtin = ROOT / "src" / "modules" / "builtins" / "museai"
    if builtin.is_dir():
        return builtin, False
    fail("Could not locate Muse-AI source tree in repository")


def strip_cfg_test_and_comments(rust_src: str) -> str:
    """Strips inline `#[cfg(test)]` tail modules, line comments, and string literals for zero-panic scanning."""
    cfg_match = re.search(r"(?m)^\s*#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]", rust_src)
    prod = rust_src[: cfg_match.start()] if cfg_match else rust_src
    cleaned_lines: list[str] = []
    for raw_line in prod.splitlines():
        no_comment = raw_line.split("//", 1)[0]
        no_strings = re.sub(r'"(?:\\.|[^"\\])*"', '""', no_comment)
        cleaned_lines.append(no_strings)
    return "\n".join(cleaned_lines)


def verify_zero_prod_panics(scan_roots: list[pathlib.Path]) -> int:
    checked = 0
    violations: list[str] = []
    for base in scan_roots:
        for rs_file in sorted(base.rglob("*.rs")):
            checked += 1
            rel = rs_file.relative_to(ROOT).as_posix()
            prod_code = strip_cfg_test_and_comments(rs_file.read_text(encoding="utf-8"))
            for label, pattern in FORBIDDEN_PROD_PATTERNS:
                if pattern.search(prod_code):
                    violations.append(f"{rel}: forbidden production `{label}`")
    if violations:
        fail("Production panic/unwrap violations:\n  " + "\n  ".join(violations))
    return checked


def verify_security_and_failover_contracts(muse_root: pathlib.Path) -> None:
    for rel_path, required_tokens, forbidden_tokens, err_msg in SECURITY_CONTRACT_RULES:
        content = (muse_root / rel_path).read_text(encoding="utf-8")
        missing = any(tok not in content for tok in required_tokens)
        banned = any(tok in content for tok in forbidden_tokens)
        if missing or banned:
            fail(err_msg)


def verify_strict_loc_ceilings(is_standalone_repo: bool) -> int:
    checked = 0
    over: list[tuple[str, int]] = []
    if is_standalone_repo:
        targets = [
            ROOT / "modules" / "muse-ai" / "src",
            ROOT / "modules" / "muse-ai" / "tests",
            ROOT / "modules" / "mcp-connect-gemini-web" / "src",
            ROOT / "modules" / "mcp-connect-gemini-web" / "tests",
            ROOT / "modules" / "daily-news" / "src",
            ROOT / "modules" / "daily-news" / "tests",
            ROOT / "modules" / "gemini-web-module" / "src",
            ROOT / "modules" / "gemini-web-module" / "tests",
            ROOT / "modules" / "colab-cron" / "src",
            ROOT / "modules" / "proxy-guard" / "src",
        ]
    else:
        targets = [ROOT / "src", ROOT / "tests"]

    for base in targets:
        if not base.exists():
            continue
        for p in sorted(base.rglob("*.rs")):
            rel = p.relative_to(ROOT).as_posix()
            lines = len(p.read_text(encoding="utf-8").splitlines())
            checked += 1
            if lines >= HARD_LOC_LIMIT:
                over.append((rel, lines))
    if over:
        fail(f"Rust files reaching/exceeding <{HARD_LOC_LIMIT} LOC ceiling: {over}")
    return checked


def main() -> None:
    muse_root, is_standalone = resolve_museai_root()
    panic_roots = (
        [ROOT / "modules" / "muse-ai" / "src"]
        if is_standalone
        else [ROOT / "src" / "modules" / "builtins" / "museai"]
    )
    zero_panic_files = verify_zero_prod_panics(panic_roots)
    verify_security_and_failover_contracts(muse_root)
    loc_files = verify_strict_loc_ceilings(is_standalone)
    mode = "gateway-modules/muse-ai" if is_standalone else "toolcase-gateway/builtins/museai"
    print(
        f"[OK] verify_museai_invariants ({mode}): "
        f"{zero_panic_files} files zero-prod-panic, 7 security/failover contracts locked, "
        f"{loc_files} Rust files strictly < {HARD_LOC_LIMIT} LOC."
    )


if __name__ == "__main__":
    main()
