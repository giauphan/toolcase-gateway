---
name: toolcase-ssh-deploy
description: >-
  Use this skill when deploying toolcase-gateway updates to the remote server
  over SSH, building the release binary, restarting PM2, and verifying live
  endpoints.
---

# Toolcase Gateway SSH & PM2 Deployment Runbook

Use the configured SSH host alias (for example `sandbox-video` in `~/.ssh/config`) to deploy `origin/main` cleanly without disturbing server runtime state.

## 1. Pre-Flight Server Inspection

Check repository state, PM2 processes, and active listener ports without printing `.env` values or git remote credentials:

```sh
ssh -o BatchMode=yes -o ConnectTimeout=10 sandbox-video '
  cd ~/toolcase-gateway
  git status --short
  git log -n 2 --oneline
  export PATH="$PATH:/home/ubuntu/.nvm/versions/node/v22.23.2/bin"
  pm2 list
  ss -tlnp | grep -E "toolcase|omniroute" || true
'
```

If `git status` shows modified or untracked source files on the server, diff them against `origin/main` first (`git fetch origin && git diff origin/main -- ...`) to confirm no unpushed server-only fixes exist before resetting tracked source paths.

**Never overwrite or delete** runtime state files: `.env`, `gateway_config.json`, `gateway_config.json.bak`, `.gw_state/`, `logs/`, `addons/`, or `plan/`.

## 2. Pull, Release Build, and Restart

```sh
ssh -o BatchMode=yes -o ConnectTimeout=10 sandbox-video '
  set -e
  export PATH="$HOME/.cargo/bin:$PATH"
  cd ~/toolcase-gateway
  git pull --ff-only origin main
  cargo build --release --locked
  ./target/release/toolcase-gateway --version
  export PATH="$PATH:/home/ubuntu/.nvm/versions/node/v22.23.2/bin"
  pm2 restart toolcase-gateway
'
```

## 3. Live Health & Boundary Verification

Confirm PM2 status (`online`), recent logs (checking for bind line and Muse handshake/startup errors without leaking secrets), and HTTP responses on `127.0.0.1:20129`:

```sh
ssh -o BatchMode=yes -o ConnectTimeout=10 sandbox-video '
  export PATH="$PATH:/home/ubuntu/.nvm/versions/node/v22.23.2/bin"
  pm2 list
  pm2 logs toolcase-gateway --lines 20 --nostream
  curl -sS -o /dev/null -w "GET /login -> %{http_code}\n" http://127.0.0.1:20129/login
  curl -sS -w "\nGET /api/v1/auth/status -> %{http_code}\n" http://127.0.0.1:20129/api/v1/auth/status
  curl -sS -o /dev/null -w "GET /dashboard -> %{http_code}\n" http://127.0.0.1:20129/dashboard
  curl -sS -o /dev/null -w "GET /omniroute/v1/models -> %{http_code}\n" http://127.0.0.1:20129/omniroute/v1/models
  curl -sS --max-time 3 -o /dev/null -w "GET /sse -> %{http_code}\n" http://127.0.0.1:20129/sse || true
'
```

## 4. Operational Notes

- If startup logs show `warning: cannot load env file ".../.env"`, check for unquoted values containing spaces or `#`/`;` characters (never print secret values when diagnosing; inspect only line numbers and key names).
- Never echo `.git/config` remote URLs containing tokens or `pm2 show` environment blocks in logs or final reports.
