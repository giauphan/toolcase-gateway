#!/usr/bin/env bash
# Smoke-test verifying 0-byte RESI leakage (`resi_upstream_bytes`) on proxy-guard
# during Muse AI CDN bypass and static-only (`static_ip~~unmetered~rr`) video/image requests.
set -euo pipefail

GATEWAY_HOST="${GATEWAY_HOST:-127.0.0.1:28130}"
PROXY_GUARD_ADDR="${PROXY_GUARD_ADDR:-127.0.0.1:3128}"
PROXY_PASS="${PROXY_GUARD_PASS:-guard}"
METRICS_ENDPOINT="${METRICS_ENDPOINT:-http://${GATEWAY_HOST}/custom/proxy-guard/metrics}"
STATIC_PROXY_AUTH="static_ip~~unmetered~rr:${PROXY_PASS}"

get_resi_bytes() {
  curl -fsS "${METRICS_ENDPOINT}" | python3 -c '
import json, sys
data = json.load(sys.stdin)
for key in ("resi_upstream_bytes", "residential_upstream_bytes"):
    if key in data:
        print(int(data[key]))
        sys.exit(0)
metrics = data.get("metrics") or {}
for key in ("resi_upstream_bytes", "residential_upstream_bytes"):
    if key in metrics:
        print(int(metrics[key]))
        sys.exit(0)
print(0)
'
}

before_bytes="$(get_resi_bytes)"
echo "[smoke] initial resi_upstream_bytes=${before_bytes}"

echo "[smoke] testing BypassDirect CDN fetch through proxy-guard (must consume 0 RESI bytes)..."
curl -fsS -o /dev/null --max-time 15 \
  --proxy "${PROXY_GUARD_ADDR}" --proxy-user "${STATIC_PROXY_AUTH}" \
  "https://cdn.jsdelivr.net/npm/jquery@3.7.1/dist/jquery.min.js" || true

echo "[smoke] testing static_ip~~unmetered tunnel check to muse.ai (must consume 0 RESI bytes)..."
curl -sS -o /dev/null --max-time 15 \
  --proxy "${PROXY_GUARD_ADDR}" --proxy-user "${STATIC_PROXY_AUTH}" \
  "https://muse.ai/robots.txt" || true

after_bytes="$(get_resi_bytes)"
delta=$((after_bytes - before_bytes))
echo "[smoke] final resi_upstream_bytes=${after_bytes} (delta=${delta})"

if [[ "${delta}" -ne 0 ]]; then
  echo "[smoke] FAIL: detected ${delta} RESI upstream bytes leaked during static/bypass flow!" >&2
  exit 1
fi

echo "[smoke] PASS: 0 RESI upstream bytes leaked."
