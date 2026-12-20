#!/usr/bin/env python3
"""Cross-repo strict security, media-integrity, repo-wide zero-panic, and Clean Architecture CI gate."""

from __future__ import annotations

import pathlib
import re
import sys
from typing import NoReturn

ROOT = pathlib.Path(__file__).resolve().parents[1]
HARD_LOC_LIMIT = 800

TEST_ONLY_FILENAMES = frozenset({"tests.rs", "test_helpers.rs"})
TEST_ONLY_SUFFIXES = ("_tests.rs", "_test_support.rs")

FORBIDDEN_PROD_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    (".unwrap()", re.compile(r"\.unwrap\s*\(")),
    (".expect()", re.compile(r"\.expect\s*\(")),
    ("panic!()", re.compile(r"\bpanic!\s*\(")),
    ("todo!()", re.compile(r"\btodo!\s*\(")),
    ("unimplemented!()", re.compile(r"\bunimplemented!\s*\(")),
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


def is_test_only_rust_file(path: pathlib.Path, base: pathlib.Path) -> bool:
    rel_parts = path.relative_to(base).parts
    return (
        "tests" in rel_parts
        or path.name in TEST_ONLY_FILENAMES
        or path.name.endswith(TEST_ONLY_SUFFIXES)
    )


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


def scan_file_for_prod_panics(rs_file: pathlib.Path) -> list[str]:
    rel = rs_file.relative_to(ROOT).as_posix()
    prod_code = strip_cfg_test_and_comments(rs_file.read_text(encoding="utf-8"))
    return [
        f"{rel}: forbidden production `{label}`"
        for label, pattern in FORBIDDEN_PROD_PATTERNS
        if pattern.search(prod_code)
    ]


def verify_zero_prod_panics(scan_roots: list[pathlib.Path]) -> int:
    checked = 0
    violations: list[str] = []
    for base in scan_roots:
        for rs_file in sorted(base.rglob("*.rs")):
            if is_test_only_rust_file(rs_file, base):
                continue
            checked += 1
            violations.extend(scan_file_for_prod_panics(rs_file))
    if violations:
        fail("Production panic/unwrap violations:\n  " + "\n  ".join(violations))
    return checked


def verify_security_and_failover_contracts(muse_root: pathlib.Path) -> None:
    webhook_rs = (muse_root / "webhook.rs").read_text(encoding="utf-8")
    if webhook_rs.count("max_redirects: 0") < 1 or "http_status_as_error: false" not in webhook_rs:
        fail("webhook.rs must enforce max_redirects: 0 and http_status_as_error: false")

    transport_rs = (muse_root / "transport.rs").read_text(encoding="utf-8")
    if "pub fn ureq_agent_no_redirect_with_timeout(" not in transport_rs or "max_redirects: 0" not in transport_rs:
        fail("transport.rs must expose ureq_agent_no_redirect_with_timeout with max_redirects: 0")
    if "pub const DEFAULT_MUSE_WS_HEARTBEAT_SECS: u64 = 10;" not in transport_rs:
        fail("transport.rs must preserve 10s WebSocket heartbeat")

    img_service = (muse_root / "image" / "service.rs").read_text(encoding="utf-8")
    if "ureq_agent_no_redirect_with_timeout(" not in img_service:
        fail("image/service.rs must use ureq_agent_no_redirect_with_timeout (max_redirects=0)")
    if ".take(max_bytes.saturating_add(1))" not in img_service or "> max_bytes" not in img_service:
        fail("image/service.rs must enforce .take(max_bytes + 1) truncation guard")

    multi_scene = (muse_root / "video" / "multi_scene.rs").read_text(encoding="utf-8")
    if "pub fn has_valid_mp4_ftyp_magic(" not in multi_scene:
        fail("video/multi_scene.rs must validate ISO-BMFF ftyp MP4 magic bytes")
    if "ureq_agent_no_redirect_with_timeout(" not in multi_scene or ".take(max_bytes.saturating_add(1))" not in multi_scene:
        fail("video/multi_scene.rs must enforce max_redirects=0 and .take(max_bytes + 1) truncation guard")

    video_media = (muse_root / "video" / "media.rs").read_text(encoding="utf-8")
    if "ureq_agent_no_redirect_with_timeout(" not in video_media or "saturating_add(1)" not in video_media:
        fail("video/media.rs must enforce max_redirects=0 and +1 overflow check on attachment downloads")

    media_sync = (muse_root / "chat" / "media_sync.rs").read_text(encoding="utf-8")
    if "pub fn process_deferred_media_frame(" not in media_sync or "classify_chat_stream_reset(code, &reason)" not in media_sync:
        fail("chat/media_sync.rs must preserve ServiceFrameKind::Reset via classify_chat_stream_reset")

    multipart_rs = (muse_root / "video" / "multipart.rs").read_text(encoding="utf-8")
    if 'fields.remove("job_id").or_else(|| fields.remove("id"))' in multipart_rs:
        fail("video/multipart.rs must NOT collapse client 'id' into parent 'job_id'")
    if 'fields.remove("job_id")' not in multipart_rs or 'fields.remove("id")' not in multipart_rs:
        fail("video/multipart.rs must preserve distinct 'job_id' and 'id' fields")

    purge_rs = (muse_root / "threads" / "purge.rs").read_text(encoding="utf-8")
    if "gateway_owned_thread_ids()" not in purge_rs or "should_purge_remote_cvm_session(" not in purge_rs:
        fail("threads/purge.rs must restrict remote CVM session deletion strictly to gateway_owned_thread_ids()")


def collect_loc_targets(is_standalone_repo: bool) -> list[pathlib.Path]:
    if not is_standalone_repo:
        return [ROOT / "src", ROOT / "tests"]
    return [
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


def verify_strict_loc_ceilings(is_standalone_repo: bool) -> int:
    checked = 0
    over: list[tuple[str, int]] = []
    for base in collect_loc_targets(is_standalone_repo):
        if not base.exists():
            continue
        for path in sorted(base.rglob("*.rs")):
            rel = path.relative_to(ROOT).as_posix()
            lines = len(path.read_text(encoding="utf-8").splitlines())
            checked += 1
            if lines >= HARD_LOC_LIMIT:
                over.append((rel, lines))
    if over:
        fail(f"Rust files reaching/exceeding <{HARD_LOC_LIMIT} LOC ceiling: {over}")
    return checked


def main() -> None:
    muse_root, is_standalone = resolve_museai_root()
    panic_roots = (
        sorted((ROOT / "modules").glob("*/src"))
        if is_standalone
        else [ROOT / "src"]
    )
    zero_panic_files = verify_zero_prod_panics(panic_roots)
    verify_security_and_failover_contracts(muse_root)
    loc_files = verify_strict_loc_ceilings(is_standalone)
    mode = "gateway-modules (all 6 Rust crates)" if is_standalone else "toolcase-gateway (full src/)"
    print(
        f"[OK] verify_museai_invariants [{mode}]: "
        f"{zero_panic_files} prod files zero-panic, 8 security/isolation contracts locked, "
        f"{loc_files} Rust files strictly < {HARD_LOC_LIMIT} LOC."
    )


if __name__ == "__main__":
    main()
