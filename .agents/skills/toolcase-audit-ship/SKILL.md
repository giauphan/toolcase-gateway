---
name: toolcase-audit-ship
description: >-
  Use this skill when implementing changes, running CodeRabbit reviews, passing
  CI, bumping versions, and merging/cleaning up branches in toolcase-gateway.
---

# Toolcase Gateway Delivery, Review, and CI Workflow

Follow this end-to-end runbook for every feature, security fix, or refactor in `toolcase-gateway`.

## 1. Worktree & Plan Isolation

Never edit the root working copy on `main` directly.

1. Create an isolated worktree from `main` and sync with `origin/main`:
   ```sh
   git worktree add -b <branch-name> ../toolcase-gateway-rs-<topic> main
   cd ../toolcase-gateway-rs-<topic>
   git pull --rebase origin main
   ```
2. Write a requirements/outcomes plan in `plan/pending/<PLAN_NAME>.md` before editing code (Goal, Input, Output [Quality, Test, Validate, Output rules, Verify], Research pointers; omit implementation code or function recipes).

## 2. Implementation & Version Hygiene

- Keep `#![forbid(unsafe_code)]`, zero async runtimes (`std::net` / `std::thread` only), and zero new crate dependencies unless explicitly approved.
- Keep modules targeted under 450 lines (800 lines hard ceiling) with `pub(crate) use` facade re-exports.
- Update `docs/SECURITY_MODEL.md` for framing, validation, limit, auth, or header changes.
- Bump `Cargo.toml` version (`PATCH` for bugfixes, `MINOR` for features) and sync `Cargo.lock` so `--locked` CI commands pass:
  ```sh
  cargo update -p toolcase-gateway --offline
  ```

## 3. CodeRabbit CLI Review Loop

1. Verify no secrets or credentials exist in tracked changes.
2. Run CodeRabbit against `main`:
   ```sh
   coderabbit review --agent --base main
   ```
3. Address all `critical`, `major`, and valid `minor` findings, and verify any `unverified_finding` items directly against the source before deciding.
4. Commit fixes and re-run review when rate limits permit.

## 4. Full CI Validation

Run every gate after the final edit:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features --locked -- -D warnings
no_proxy="*" NO_PROXY="*" cargo test --all-targets --locked
cargo build --release --locked
```

If frontend JS under `assets/` was modified, also run:

```sh
node --check assets/ui/dashboard.js
```

> **Note**: `tests/ui_auth_session_flow_tests.rs` runs 600k-iteration PBKDF2 in debug mode with a 20s per-request timeout; avoid running competing heavy Cargo builds in parallel during that test binary.

## 5. Land, Clean Up, and Push

1. Move the completed plan to `plan/done/<PLAN_NAME>.md` (and preserve a copy in the root repo's `plan/done/` if `plan/` is git-excluded).
2. Fast-forward merge into `main` from the root repository, remove the worktree, and delete the branch:
   ```sh
   cd /home/ubuntu/toolcase-gateway-rs
   git merge --ff-only <branch-name>
   git worktree remove --force ../toolcase-gateway-rs-<topic>
   git worktree prune
   git branch -d <branch-name>
   ```
3. Re-verify `cargo fmt --all -- --check` and `cargo clippy --all-targets --locked -- -D warnings` on `main`.
4. Push `git push origin main` only when the user explicitly requests pushing.
