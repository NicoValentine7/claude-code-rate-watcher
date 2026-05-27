# 0002 Local Diagnostic Logging

Status: Accepted

## Context

Authentication, statusline freshness, and API fallback failures can leave the popover waiting without enough evidence to diagnose what happened. macOS unified logs are noisy and can be hard to collect from a normal user install.

## Decision

- Write a local diagnostic log to `~/Library/Logs/Claude Code Rate Watcher/ccrw.log`.
- Keep log entries sanitized: record event names, booleans, retry counts, byte counts, exit status, paths, and short error classes/previews only.
- Do not write OAuth tokens, cookies, API keys, raw credential payloads, or full login command output.
- Rotate the log at roughly 1 MiB to `ccrw.log.1`.
- Treat fresh statusline heartbeats without rate-limit values as unusable for Claude Code display so `API Direct Read` can fall back to the API instead of getting stuck.

## Why

The app needs enough local evidence to debug login and rate-limit display failures without asking users to grant broad system-log access or copy sensitive credential material.

## Consequences

- Users and maintainers can inspect one app-owned log file for troubleshooting.
- The log may include local file paths and sanitized command/API error summaries.
- Detailed API response bodies and credential values remain unavailable by design; deeper debugging still requires an explicit development build or manual reproduction.

## Verification Expectations

- `cargo test`
- `cargo build --release`
- Review log call sites for accidental token, cookie, OAuth code, or raw keychain payload output.
