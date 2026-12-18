#!/usr/bin/env bash
set -euo pipefail
LOG_FILE=/home/ubuntu/toolcase-gateway/logs/muse_vm_cron.log
if [[ -f "$LOG_FILE" ]] && [[ "$(wc -c < "$LOG_FILE")" -gt 5242880 ]]; then
  tail -n 2000 "$LOG_FILE" > "$LOG_FILE.tmp" && mv "$LOG_FILE.tmp" "$LOG_FILE"
fi
exec /usr/bin/python3 /home/ubuntu/toolcase-gateway/scripts/muse_vm_cron.py \
  --target-active 75 \
  --max-add-per-run 10 \
  --on-switch-cmd "/home/ubuntu/.nvm/versions/node/v22.23.2/bin/pm2 restart toolcase-gateway --update-env"
