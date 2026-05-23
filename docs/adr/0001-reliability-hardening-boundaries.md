# 0001 Reliability Hardening Boundaries

Status: Accepted

## Context

Claude Code Rate Watcher updates itself, reads Claude/Codex local state, installs Claude Code statusline integration, and reacts to file watcher hints. These are operational boundaries where stale data, destructive replacement, or accidental config overwrite can make the app hard to recover.

## Decision

- Use a non-destructive single-instance file lock instead of killing existing processes by PID.
- Classify installs as `Homebrew`, `AppBundle`, `LooseBinary`, or `Unknown`; direct binary replacement is only allowed for loose binaries.
- Stage auto-updates in a temporary location, verify `ccrw --version`, back up the current binary, and roll back on replacement or verification failure.
- Preserve existing `statusLine.command` by chaining it through the CCRW helper instead of overwriting it.
- Treat file watcher events as hints and keep polling fallbacks for Codex/statusline data.
- Keep Claude/Codex freshness and source arbitration in typed code instead of spreading ad hoc comparison logic through the UI loop.
- Require hand-written release notes and Homebrew formula checks in release automation.

## Why

These boundaries reduce the chance of data loss, surprise process termination, broken user config, and unrecoverable self-update failures. The app should degrade toward stale/missing state and retry paths instead of taking destructive action.

## Consequences

- Existing running instances are no longer killed automatically; a second launch exits if the lock is held.
- App bundle installs no longer use direct auto-update until releases ship an app-bundle-aware updater.
- Release tags must have `docs/release-notes/vX.Y.Z.md` before the workflow can publish.
- More of the runtime behavior is covered by unit-testable boundaries for auth, HTTP, backoff, watcher hints, notifications, and source arbitration.

## Verification Expectations

- `cargo test`
- `cargo build --release`
- Workflow YAML parses locally
- PR review should pay special attention to updater rollback edge cases, statusline chaining compatibility, and release workflow token handling.
