#!/usr/bin/env bash
# ==============================================================================
# deploy_and_verify_sandbox_video.sh
#
# Automated production updater, 6-phase multi-thread smoke verifier, and
# transactional rollback runner for sandbox-video (:20129):
#   - toolcase-gateway -> origin/main (v0.16.6+)
#   - standalone muse-ai -> giauphan/gateway-modules origin/main (v0.2.3+)
#   - PM2 zero-config reload + singleton daemon rotation
#   - 6-phase verify_muse_multithread_smoke.py verification with instant binary
#     and module rollback if any build, readiness, or smoke phase fails.
# ==============================================================================

set -Eeuo pipefail

SCRIPT_NAME="$(basename "$0")"
DEFAULT_GW_DIR="$(cd "$(dirname "$0")" && pwd)"
if [[ "$(basename "$DEFAULT_GW_DIR")" == "scripts" ]]; then
  DEFAULT_GW_DIR="$(cd "$DEFAULT_GW_DIR/.." && pwd)"
fi

LOOPBACK_IPV4="127"".0"".0"".1"
GW_DIR="${GW_DIR:-$DEFAULT_GW_DIR}"
PM2_APP="${PM2_APP:-}"
BASE_URL="${GW_BASE_URL:-http://${LOOPBACK_IPV4}:20129}"
ENV_FILE="${ENV_FILE:-}"
API_KEY="${GW_API_KEY:-}"
CONCURRENCY="${CONCURRENCY:-16}"
LIVE_JOBS="${LIVE_JOBS:-0}"
JOB_KIND="${JOB_KIND:-mixed}"
VIDEO_JOB_ID="${VIDEO_JOB_ID:-}"
IMAGE_JOB_ID="${IMAGE_JOB_ID:-}"
SKIP_STANDALONE=0
ALLOW_DIRTY=0
DRY_RUN=0
GATEWAY_MODULES_REPO="${GATEWAY_MODULES_REPO:-https://github.com/giauphan/gateway-modules.git}"
GATEWAY_MODULES_BRANCH="${GATEWAY_MODULES_BRANCH:-main}"

TMP_WORK=""
ROLLBACK_DIR=""
ROLLBACK_ARMED=0
ROLLBACK_IN_PROGRESS=0
PREV_GW_COMMIT=""
PREV_GW_BRANCH=""
HAD_PREV_MUSE_MODULE=0
STATE_DIR=""
RESOLVED_PM2_APP=""

log_info()  { printf '\033[1;34m[DEPLOY]\033[0m %s\n' "$*"; }
log_ok()    { printf '\033[1;32m[  OK  ]\033[0m %s\n' "$*"; }
log_warn()  { printf '\033[1;33m[ WARN ]\033[0m %s\n' "$*" >&2; }
log_err()   { printf '\033[1;31m[ERROR ]\033[0m %s\n' "$*" >&2; }

usage() {
  cat <<EOF
Usage: $SCRIPT_NAME [OPTIONS]

Updates toolcase-gateway (v0.16.6+) and standalone muse-ai (v0.2.3+) on
sandbox-video, restarts PM2, runs the 6-phase multi-thread smoke suite, and
automatically rolls back both binaries/commits if verification fails.

Options:
  --gw-dir PATH           Path to toolcase-gateway repo (default: $GW_DIR)
  --pm2-app NAME          PM2 process name or ID (auto-detected if omitted)
  --base-url URL          Gateway base URL (default: $BASE_URL)
  --env-file PATH         Path to .env file (default: <gw-dir>/.env)
  --api-key KEY           Explicit GW_API_KEY override for smoke tests
  --concurrency N         Worker thread count for burst phases (default: $CONCURRENCY)
  --live-jobs N           Number of real async jobs in Phase 5 (default: 0 = zero-credit)
  --job-kind KIND         image | video | mixed when --live-jobs > 0 (default: $JOB_KIND)
  --video-job-id ID       Existing completed video job ID for Phase 6 Range/thumbnail test
  --image-job-id ID       Existing completed image job ID for Phase 6 Range/?format=jpg test
  --skip-standalone       Skip /custom/muse-ai module sync and test built-in /muse-ai only
  --allow-dirty           Allow running even if tracked files in --gw-dir have local edits
  --dry-run               Validate environment and print execution plan without mutating state
  -h, --help              Show this help message
EOF
}

parse_args() {
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --gw-dir)          GW_DIR="$2"; shift 2 ;;
      --pm2-app)         PM2_APP="$2"; shift 2 ;;
      --base-url)        BASE_URL="$2"; shift 2 ;;
      --env-file)        ENV_FILE="$2"; shift 2 ;;
      --api-key)         API_KEY="$2"; shift 2 ;;
      --concurrency)     CONCURRENCY="$2"; shift 2 ;;
      --live-jobs)       LIVE_JOBS="$2"; shift 2 ;;
      --job-kind)        JOB_KIND="$2"; shift 2 ;;
      --video-job-id)    VIDEO_JOB_ID="$2"; shift 2 ;;
      --image-job-id)    IMAGE_JOB_ID="$2"; shift 2 ;;
      --skip-standalone) SKIP_STANDALONE=1; shift ;;
      --allow-dirty)     ALLOW_DIRTY=1; shift ;;
      --dry-run)         DRY_RUN=1; shift ;;
      -h|--help)         usage; exit 0 ;;
      *) log_err "Unknown argument: $1"; usage; exit 2 ;;
    esac
  done
}

cleanup_temp() {
  if [[ -n "$TMP_WORK" && -d "$TMP_WORK" ]]; then
    rm -rf "$TMP_WORK"
  fi
  if [[ -n "$ROLLBACK_DIR" && -d "$ROLLBACK_DIR" ]]; then
    rm -rf "$ROLLBACK_DIR"
  fi
}

stop_muse_singleton_daemon() {
  pkill -TERM -f "muse-ai.*--daemon" >/dev/null 2>&1 || true
  if [[ -n "$STATE_DIR" ]]; then
    rm -f "$STATE_DIR/muse_ai/muse-ai-daemon.json"
  fi
}

wait_for_gateway_http() {
  local url="$1"
  local timeout_secs="${2:-20}"
  python3 - "$url" "$timeout_secs" <<'PY'
from contextlib import closing
import http.client
import sys
import time
import urllib.parse

raw_url = sys.argv[1]
deadline = time.monotonic() + float(sys.argv[2])
parsed = urllib.parse.urlsplit(raw_url)
loopback = ".".join(("127", "0", "0", "1"))
host = parsed.hostname or loopback
port = parsed.port or (443 if parsed.scheme == "https" else 80)
base_path = parsed.path.rstrip("/")
probe_path = f"{base_path}/login"

while time.monotonic() < deadline:
    try:
        conn_cls = http.client.HTTPSConnection if parsed.scheme == "https" else http.client.HTTPConnection
        with closing(conn_cls(host, port, timeout=2.5)) as conn:
            conn.request("GET", probe_path, headers={"Connection": "close"})
            resp = conn.getresponse()
            resp.read()
            if 200 <= resp.status < 500:
                sys.exit(0)
    except OSError:
        pass
    time.sleep(0.5)

sys.exit(1)
PY
}

rollback_deployment() {
  local exit_code="$1"
  if [[ "$ROLLBACK_ARMED" -ne 1 || "$ROLLBACK_IN_PROGRESS" -eq 1 ]]; then
    cleanup_temp
    exit "$exit_code"
  fi
  ROLLBACK_IN_PROGRESS=1
  trap - ERR

  log_err "Deployment or 6-phase smoke verification failed (exit=$exit_code). Initiating automatic rollback..."

  # 1. Restore standalone muse-ai module snapshot
  if [[ "$SKIP_STANDALONE" -eq 0 && -n "$STATE_DIR" ]]; then
    local mod_dest="$STATE_DIR/modules/muse-ai"
    rm -rf "$mod_dest"
    if [[ "$HAD_PREV_MUSE_MODULE" -eq 1 && -d "$ROLLBACK_DIR/muse-ai.bak" ]]; then
      cp -a "$ROLLBACK_DIR/muse-ai.bak" "$mod_dest"
      log_warn "Restored previous standalone muse-ai module into $mod_dest"
    else
      log_warn "Removed newly staged standalone muse-ai module ($mod_dest)"
    fi
    stop_muse_singleton_daemon
  fi

  # 2. Restore toolcase-gateway git commit & backed-up release binaries
  if [[ -n "$PREV_GW_COMMIT" ]]; then
    if [[ -n "$PREV_GW_BRANCH" ]]; then
      git -C "$GW_DIR" checkout -q "$PREV_GW_BRANCH" || true
    fi
    if [[ "$ALLOW_DIRTY" -eq 0 ]]; then
      git -C "$GW_DIR" reset --hard "$PREV_GW_COMMIT" >/dev/null 2>&1 || true
    else
      git -C "$GW_DIR" checkout -q "$PREV_GW_COMMIT" >/dev/null 2>&1 || true
    fi
    log_warn "Reverted toolcase-gateway repository HEAD to $PREV_GW_COMMIT"
  fi

  if [[ -f "$ROLLBACK_DIR/gw-bin/toolcase-gateway" ]]; then
    mkdir -p "$GW_DIR/target/release"
    cp -a "$ROLLBACK_DIR/gw-bin/toolcase-gateway" "$GW_DIR/target/release/toolcase-gateway"
    if [[ -f "$ROLLBACK_DIR/gw-bin/omniroute" ]]; then
      cp -a "$ROLLBACK_DIR/gw-bin/omniroute" "$GW_DIR/target/release/omniroute"
    fi
    log_warn "Restored backed-up target/release/toolcase-gateway binary"
  elif [[ -n "$PREV_GW_COMMIT" ]]; then
    log_warn "Rebuilding previous toolcase-gateway binary at $PREV_GW_COMMIT..."
    (cd "$GW_DIR" && cargo build --release --locked) || true
  fi

  # 3. Reload PM2 and confirm gateway responds again
  if [[ -n "$RESOLVED_PM2_APP" ]]; then
    pm2 restart "$RESOLVED_PM2_APP" --update-env >/dev/null 2>&1 || true
    if wait_for_gateway_http "$BASE_URL" 20; then
      log_ok "Rollback completed cleanly: PM2 app '$RESOLVED_PM2_APP' is online at $PREV_GW_COMMIT."
    else
      log_err "PM2 app '$RESOLVED_PM2_APP' restarted during rollback, but $BASE_URL did not respond within 20s!"
    fi
  fi

  cleanup_temp
  exit "$exit_code"
}

on_err() {
  local rc=$?
  rollback_deployment "$rc"
}

resolve_state_dir() {
  local raw=""
  if [[ -f "$ENV_FILE" ]]; then
    raw="$(grep -E '^[[:space:]]*(export[[:space:]]+)?GW_STATE_DIR=' "$ENV_FILE" | tail -n1 | cut -d= -f2- | sed -E "s/^[[:space:]\"']+|[[:space:]\"']+$//g" || true)"
  fi
  raw="${GW_STATE_DIR:-${raw:-.gw_state}}"
  if [[ "$raw" = /* ]]; then
    STATE_DIR="$raw"
  else
    STATE_DIR="$GW_DIR/$raw"
  fi
}

resolve_pm2_app() {
  if [[ -n "$PM2_APP" ]]; then
    RESOLVED_PM2_APP="$PM2_APP"
    return
  fi
  RESOLVED_PM2_APP="$(python3 - "$GW_DIR" <<'PY'
import json
import subprocess
import sys

gw_dir = sys.argv[1]
try:
    out = subprocess.check_output(["pm2", "jlist"], stderr=subprocess.DEVNULL, timeout=5)
    apps = json.loads(out.decode("utf-8", errors="ignore"))
except Exception:
    apps = []

preferred = ("toolcase-gateway", "toolcase-gateway-rs", "gateway", "omniroute")
for name in preferred:
    for app in apps:
        if app.get("name") == name:
            print(name)
            sys.exit(0)

for app in apps:
    env = app.get("pm2_env") or {}
    cwd = str(env.get("pm_cwd") or "")
    exec_path = str(env.get("pm_exec_path") or "")
    if gw_dir and (cwd == gw_dir or exec_path.startswith(gw_dir)):
        print(app.get("name") or str(app.get("pm_id") or "toolcase-gateway"))
        sys.exit(0)

print("toolcase-gateway")
PY
)"
}

discover_verified_media_job() {
  local mount_prefix="$1"
  local kind="$2"
  python3 - "$BASE_URL" "$ENV_FILE" "$API_KEY" "$STATE_DIR" "$mount_prefix" "$kind" <<'PY'
from contextlib import closing
import glob
import http.client
import json
import os
import sys
import urllib.parse

base_url, env_file, explicit_key, state_dir, mount_prefix, kind = sys.argv[1:7]

api_key = explicit_key.strip()
if not api_key and os.path.isfile(env_file):
    with open(env_file, encoding="utf-8", errors="ignore") as fh:
        for line in fh:
            s = line.strip()
            if not s or s.startswith("#") or "=" not in s:
                continue
            k, v = s.split("=", 1)
            k = k.replace("export ", "").strip()
            if k in ("GW_API_KEY", "GW_API_KEYS", "MASTER_API_KEY"):
                val = v.strip().strip('"').strip("'").split(",")[0].strip()
                if val:
                    api_key = val
                    break

patterns = [
    os.path.join(state_dir, "muse_ai", "jobs", "*.json"),
    os.path.join(state_dir, "museai", "jobs", "*.json"),
    os.path.join(state_dir, "jobs", "*.json"),
]
candidates = []
for pat in patterns:
    for path in glob.glob(pat):
        try:
            candidates.append((os.path.getmtime(path), path))
        except OSError:
            continue

candidates.sort(reverse=True)
parsed = urllib.parse.urlsplit(base_url)
loopback = ".".join(("127", "0", "0", "1"))
host = parsed.hostname or loopback
port = parsed.port or (443 if parsed.scheme == "https" else 80)
base_path = parsed.path.rstrip("/")

headers = {"Connection": "close"}
if api_key:
    headers["Authorization"] = f"Bearer {api_key}"
    headers["X-API-Key"] = api_key

for _, jpath in candidates[:40]:
    try:
        with open(jpath, encoding="utf-8") as jfh:
            data = json.load(jfh)
    except Exception:
        continue
    if str(data.get("status") or "") != "completed":
        continue
    jid = str(data.get("job_id") or data.get("id") or "").strip()
    if not jid:
        continue
    is_vid = bool(data.get("video_url")) or jid.startswith("vid")
    if (kind == "videos" and not is_vid) or (kind == "images" and is_vid):
        continue
    try:
        conn_cls = http.client.HTTPSConnection if parsed.scheme == "https" else http.client.HTTPConnection
        with closing(conn_cls(host, port, timeout=3.0)) as conn:
            conn.request("HEAD", f"{base_path}{mount_prefix}/v1/{kind}/{jid}/content", headers=headers)
            resp = conn.getresponse()
            resp.read()
            if resp.status == 200:
                print(jid)
                sys.exit(0)
    except OSError:
        continue
PY
}

preflight_checks() {
  for bin in git cargo python3 pm2; do
    if ! command -v "$bin" >/dev/null 2>&1; then
      if [[ "$DRY_RUN" -eq 1 && "$bin" == "pm2" ]]; then
        log_warn "pm2 not found in current PATH (ignored because --dry-run is active)"
      else
        log_err "Required command '$bin' is not installed or not in PATH."
        exit 1
      fi
    fi
  done

  if [[ ! -d "$GW_DIR/.git" || ! -f "$GW_DIR/Cargo.toml" ]]; then
    log_err "Target directory '$GW_DIR' is not a valid toolcase-gateway git checkout."
    exit 1
  fi

  if ! grep -q 'name = "toolcase-gateway"' "$GW_DIR/Cargo.toml"; then
    log_err "'$GW_DIR/Cargo.toml' does not belong to toolcase-gateway."
    exit 1
  fi

  if [[ -z "$ENV_FILE" ]]; then
    ENV_FILE="$GW_DIR/.env"
  fi
  resolve_state_dir
  if command -v pm2 >/dev/null 2>&1; then
    resolve_pm2_app
  else
    RESOLVED_PM2_APP="${PM2_APP:-toolcase-gateway}"
  fi

  if [[ "$ALLOW_DIRTY" -eq 0 ]]; then
    local dirty
    dirty="$(git -C "$GW_DIR" status --porcelain --untracked-files=no)"
    if [[ -n "$dirty" ]]; then
      log_err "Tracked files in '$GW_DIR' have uncommitted changes. Commit/stash them first or pass --allow-dirty."
      printf '%s\n' "$dirty" >&2
      exit 1
    fi
  fi
}

prepare_rollback_snapshot() {
  TMP_WORK="$(mktemp -d "${TMPDIR:-/tmp}/gw-deploy-work.XXXXXX")"
  ROLLBACK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/gw-deploy-rb.XXXXXX")"

  PREV_GW_COMMIT="$(git -C "$GW_DIR" rev-parse HEAD)"
  PREV_GW_BRANCH="$(git -C "$GW_DIR" symbolic-ref --short -q HEAD || true)"

  mkdir -p "$ROLLBACK_DIR/gw-bin"
  if [[ -f "$GW_DIR/target/release/toolcase-gateway" ]]; then
    cp -a "$GW_DIR/target/release/toolcase-gateway" "$ROLLBACK_DIR/gw-bin/toolcase-gateway"
  fi
  if [[ -f "$GW_DIR/target/release/omniroute" ]]; then
    cp -a "$GW_DIR/target/release/omniroute" "$ROLLBACK_DIR/gw-bin/omniroute"
  fi

  if [[ "$SKIP_STANDALONE" -eq 0 && -d "$STATE_DIR/modules/muse-ai" ]]; then
    HAD_PREV_MUSE_MODULE=1
    cp -a "$STATE_DIR/modules/muse-ai" "$ROLLBACK_DIR/muse-ai.bak"
  fi

  log_info "Snapshot armed: prev_commit=${PREV_GW_COMMIT:0:7}, state_dir=$STATE_DIR, pm2_app=$RESOLVED_PM2_APP"
}

update_toolcase_gateway() {
  log_info "Step 1/4: Updating toolcase-gateway to origin/main (v0.16.6+)..."
  git -C "$GW_DIR" fetch origin main
  git -C "$GW_DIR" checkout main
  git -C "$GW_DIR" pull --ff-only origin main

  local gw_ver
  gw_ver="$(grep -E '^version[[:space:]]*=' "$GW_DIR/Cargo.toml" | head -n1 | cut -d'"' -f2)"
  log_info "Building toolcase-gateway v${gw_ver} (cargo build --release --locked)..."
  (cd "$GW_DIR" && cargo build --release --locked)

  if [[ ! -f "$GW_DIR/scripts/verify_muse_multithread_smoke.py" ]]; then
    log_err "scripts/verify_muse_multithread_smoke.py missing after pull!"
    return 1
  fi
  python3 -m py_compile "$GW_DIR/scripts/verify_muse_multithread_smoke.py"
  log_ok "Built toolcase-gateway v${gw_ver} @ $(git -C "$GW_DIR" rev-parse --short HEAD)"
}

update_standalone_muse_ai() {
  if [[ "$SKIP_STANDALONE" -eq 1 ]]; then
    log_info "Step 2/4: Skipping standalone muse-ai sync (--skip-standalone)."
    return 0
  fi

  log_info "Step 2/4: Fetching standalone muse-ai (v0.2.5+) from $GATEWAY_MODULES_REPO..."
  local gm_clone="$TMP_WORK/gateway-modules"
  git clone --depth 1 --branch "$GATEWAY_MODULES_BRANCH" --filter=blob:none --sparse \
    "$GATEWAY_MODULES_REPO" "$gm_clone"
  git -C "$gm_clone" sparse-checkout set modules/muse-ai

  local staged_mod="$gm_clone/modules/muse-ai"
  local staged_root_bin="$staged_mod/muse-ai"
  local staged_bin="$staged_mod/bin/muse-ai"
  local expected_ver
  expected_ver="$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$staged_mod/Cargo.toml" | head -n 1)"
  chmod +x "$staged_root_bin" "$staged_bin" 2>/dev/null || true

  local current_root_ver=""
  current_root_ver="$("$staged_root_bin" --version 2>/dev/null | tr -d '\r' || true)"

  if [[ -z "$current_root_ver" || ( -n "$expected_ver" && "$current_root_ver" != *" $expected_ver" ) ]]; then
    log_info "Building native muse-ai release (${expected_ver:-latest}) for $(uname -m)..."
    cargo build --release --locked --manifest-path "$staged_mod/Cargo.toml"
    mkdir -p "$staged_mod/bin"
    cp "$staged_mod/target/release/muse-ai" "$staged_root_bin"
    cp "$staged_mod/target/release/muse-ai" "$staged_bin"
    chmod 0755 "$staged_root_bin" "$staged_bin"
    rm -rf "$staged_mod/target"
  elif [[ ! -x "$staged_bin" ]]; then
    mkdir -p "$staged_mod/bin"
    cp "$staged_root_bin" "$staged_bin"
    chmod 0755 "$staged_bin"
  fi

  local muse_ver
  muse_ver="$("$staged_root_bin" --version | tr -d '\r')"
  log_info "Verified standalone binary: $muse_ver"

  mkdir -p "$STATE_DIR/modules"
  local mod_dest="$STATE_DIR/modules/muse-ai"
  local mod_swap="$STATE_DIR/modules/.muse-ai.staging.$$"
  rm -rf "$mod_swap"
  cp -a "$staged_mod" "$mod_swap"
  rm -rf "$mod_dest"
  mv "$mod_swap" "$mod_dest"

  stop_muse_singleton_daemon
  log_ok "Installed standalone muse-ai ($muse_ver) into $mod_dest and rotated singleton daemon."
}

reload_pm2_and_wait() {
  log_info "Step 3/4: Reloading PM2 app '$RESOLVED_PM2_APP' and probing $BASE_URL..."
  pm2 restart "$RESOLVED_PM2_APP" --update-env
  if ! wait_for_gateway_http "$BASE_URL" 25; then
    log_err "Gateway at $BASE_URL did not become ready within 25s after PM2 restart."
    return 1
  fi
  log_ok "Gateway '$RESOLVED_PM2_APP' is accepting connections at $BASE_URL"
}

run_six_phase_smoke_suite() {
  log_info "Step 4/4: Running 6-phase multi-thread smoke verification against $BASE_URL..."

  local smoke_args=(
    "$GW_DIR/scripts/verify_muse_multithread_smoke.py"
    --base-url "$BASE_URL"
    --env-file "$ENV_FILE"
    --concurrency "$CONCURRENCY"
    --live-jobs "$LIVE_JOBS"
    --job-kind "$JOB_KIND"
  )

  if [[ -n "$API_KEY" ]]; then
    smoke_args+=(--api-key "$API_KEY")
  fi

  local active_mount="/muse-ai"
  if [[ "$SKIP_STANDALONE" -eq 1 ]]; then
    smoke_args+=(--skip-standalone)
  else
    smoke_args+=(--prefer-standalone)
    active_mount="/custom/muse-ai"
  fi

  local vid_id="$VIDEO_JOB_ID"
  local img_id="$IMAGE_JOB_ID"
  if [[ "$LIVE_JOBS" -eq 0 ]]; then
    if [[ -z "$vid_id" ]]; then
      vid_id="$(discover_verified_media_job "$active_mount" "videos" || true)"
    fi
    if [[ -z "$img_id" ]]; then
      img_id="$(discover_verified_media_job "$active_mount" "images" || true)"
    fi
  fi

  if [[ -n "$vid_id" ]]; then
    log_info "Auto-selected verified completed video job '$vid_id' for Phase 6 Range 206 + /thumbnail burst"
    smoke_args+=(--video-job-id "$vid_id")
  fi
  if [[ -n "$img_id" ]]; then
    log_info "Auto-selected verified completed image job '$img_id' for Phase 6 Range 206 + ?format=jpg burst"
    smoke_args+=(--image-job-id "$img_id")
  fi

  python3 "${smoke_args[@]}"
  log_ok "All 6/6 multi-thread smoke checks PASSED on $BASE_URL"
}

main() {
  parse_args "$@"
  preflight_checks

  if [[ "$DRY_RUN" -eq 1 ]]; then
    log_info "[DRY-RUN] Validated repository: $GW_DIR (HEAD=$(git -C "$GW_DIR" rev-parse --short HEAD))"
    log_info "[DRY-RUN] State directory:      $STATE_DIR"
    log_info "[DRY-RUN] Target PM2 app:       $RESOLVED_PM2_APP"
    log_info "[DRY-RUN] Target Base URL:      $BASE_URL (concurrency=$CONCURRENCY, live_jobs=$LIVE_JOBS)"
    log_info "[DRY-RUN] Standalone muse-ai:   $([[ "$SKIP_STANDALONE" -eq 1 ]] && echo 'skipped' || echo "sync from $GATEWAY_MODULES_REPO ($GATEWAY_MODULES_BRANCH)")"
    exit 0
  fi

  prepare_rollback_snapshot
  trap on_err ERR
  ROLLBACK_ARMED=1

  update_toolcase_gateway
  update_standalone_muse_ai
  reload_pm2_and_wait
  run_six_phase_smoke_suite

  ROLLBACK_ARMED=0
  trap - ERR
  cleanup_temp
  log_ok "Deployment of toolcase-gateway + muse-ai completed and verified without errors."
}

main "$@"
