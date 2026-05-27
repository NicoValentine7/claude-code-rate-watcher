# 0003 Claude Code Login Boundary

Status: Accepted

## Context

Running `claude auth login` from the hidden app process can show repeated macOS password prompts and still return success without leaving Claude Code logged in. Treating that exit status as a completed login causes CCRW to continue into Keychain/API polling with stale credentials.

## Decision

- Do not run `claude auth login` invisibly from CCRW.
- Use `claude auth status` as the lightweight login check from the popover, and trust the JSON `loggedIn` field rather than the process exit status alone.
- Treat the popover login check as statusline-only. It must not clear API auth backoff or trigger Keychain/API Direct Read by itself.
- When Claude Code is logged out, show manual Terminal guidance instead of reading Keychain credentials.
- Only proceed into Keychain/API Direct Read when Claude Code reports a logged-in status.
- Read the Claude Code bearer token and expiry state from a single Keychain access per API poll.

## Why

Authentication should be explicit and understandable. A menu bar utility should not surprise users with repeated password prompts or treat a spawned login helper's exit code as proof that the account is ready.

## Consequences

- Users may need to run `claude auth login` in Terminal before API Direct Read can work.
- CCRW avoids Keychain access and API refresh attempts while Claude Code is logged out.
- Clicking `Check Login` cannot fix an expired API token by itself, but it also should not surprise the user with macOS password prompts.
- If Claude Code changes the JSON shape of `auth status`, this boundary may need adjustment.

## Verification Expectations

- `cargo test`
- `cargo build --release`
- Manual check: logged-out Claude Code should show a login/check prompt without repeated password prompts.
