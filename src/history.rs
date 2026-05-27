//! Local usage-history recording (Phase 1 of #6).
//!
//! Captures a point-in-time snapshot of the Claude/Codex rate-limit utilization
//! and appends it to an on-disk JSONL ring buffer. This is the client-only
//! foundation: a later phase can batch-sync this buffer to a Cloudflare Worker,
//! but recording works fully offline with zero backend.
//!
//! Recording is invoked from the 30s `TimerTick` in `main.rs`. The recorder
//! self-throttles (so it is also safe to call from more frequent code paths)
//! and only ever runs on the single event-loop thread, so file access needs no
//! cross-thread locking.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::{api_client, codex_rate};

/// Minimum wall-clock gap between two recorded snapshots. Kept just under the
/// 30s UI tick so a normal tick is never skipped by scheduling jitter, while
/// bursty callers (e.g. file-change refreshes) cannot flood the buffer.
const MIN_RECORD_INTERVAL: Duration = Duration::from_secs(25);

/// Maximum snapshot lines retained on disk. At ~1 line / 30s this is ~7 days of
/// raw history before the oldest lines are pruned.
const MAX_BUFFER_LINES: usize = 20_160;

/// How many appends trigger a prune pass. Amortizes the O(n) rewrite cost
/// (~every 2 hours at the 30s cadence) instead of rewriting on every append.
const PRUNE_EVERY: u32 = 256;

/// File name for the on-disk buffer, stored next to `config.json`.
const BUFFER_FILE_NAME: &str = "history-buffer.jsonl";

/// A single point-in-time capture of rate-limit utilization across sources.
///
/// Percentages are `Option` because a source may be unauthenticated, missing,
/// or not yet loaded. Absent fields are omitted from the JSON line to keep the
/// buffer compact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSnapshot {
    /// RFC 3339 timestamp (UTC) of when the snapshot was captured.
    pub ts: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_5h: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_week: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_5h: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_week: Option<u32>,
    /// Whether the Claude figures came from a live read at capture time.
    pub claude_live: bool,
    /// Whether the Codex figures came from a live read at capture time.
    pub codex_live: bool,
}

impl UsageSnapshot {
    /// Builds a snapshot from the current source data using the provided
    /// timestamp. Time is injected so the core logic stays deterministic and
    /// testable.
    pub fn capture(
        api_data: &api_client::ApiRateLimitData,
        codex_data: Option<&codex_rate::CodexRateLimitData>,
        ts: impl Into<String>,
    ) -> Self {
        Self {
            ts: ts.into(),
            claude_5h: api_data.five_hour_percent,
            claude_week: api_data.seven_day_percent,
            codex_5h: codex_data.and_then(|data| data.five_hour_percent),
            codex_week: codex_data.and_then(|data| data.seven_day_percent),
            claude_live: api_data.is_live,
            codex_live: codex_data.is_some_and(|data| data.is_live),
        }
    }

    /// True when at least one source reported a usable percentage. Empty
    /// snapshots are not worth persisting.
    pub fn has_any_data(&self) -> bool {
        self.claude_5h.is_some()
            || self.claude_week.is_some()
            || self.codex_5h.is_some()
            || self.codex_week.is_some()
    }
}

/// Serializes a snapshot to a single compact JSON line (no trailing newline).
pub fn to_jsonl_line(snapshot: &UsageSnapshot) -> Result<String, serde_json::Error> {
    serde_json::to_string(snapshot)
}

/// Returns the newest `max` lines, dropping the oldest when over capacity.
fn trim_to_capacity(lines: Vec<String>, max: usize) -> Vec<String> {
    let len = lines.len();
    if len <= max {
        return lines;
    }
    lines.into_iter().skip(len - max).collect()
}

/// Default buffer path: `<config_dir>/claude-code-rate-watcher/history-buffer.jsonl`.
/// Mirrors the `config.rs` path convention.
fn default_buffer_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("claude-code-rate-watcher").join(BUFFER_FILE_NAME))
}

/// Throttled appender for usage snapshots backed by an on-disk JSONL ring.
#[derive(Debug)]
pub struct HistoryRecorder {
    path: Option<PathBuf>,
    min_interval: Duration,
    max_lines: usize,
    prune_every: u32,
    last_recorded: Option<Instant>,
    appends_since_prune: u32,
}

impl Default for HistoryRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl HistoryRecorder {
    /// Recorder writing to the default buffer path with production settings.
    pub fn new() -> Self {
        Self::with_settings(
            default_buffer_path(),
            MIN_RECORD_INTERVAL,
            MAX_BUFFER_LINES,
            PRUNE_EVERY,
        )
    }

    /// Recorder with explicit settings — used by tests to inject a temp path
    /// and small thresholds.
    pub fn with_settings(
        path: Option<PathBuf>,
        min_interval: Duration,
        max_lines: usize,
        prune_every: u32,
    ) -> Self {
        Self {
            path,
            min_interval,
            max_lines,
            prune_every: prune_every.max(1),
            last_recorded: None,
            appends_since_prune: 0,
        }
    }

    /// Records a snapshot when the throttle interval has elapsed and at least
    /// one source has data. Returns `true` only when a line was written.
    pub fn maybe_record(
        &mut self,
        api_data: &api_client::ApiRateLimitData,
        codex_data: Option<&codex_rate::CodexRateLimitData>,
        now: Instant,
        ts: impl Into<String>,
    ) -> bool {
        if !self.is_due(now) {
            return false;
        }
        let snapshot = UsageSnapshot::capture(api_data, codex_data, ts);
        if !snapshot.has_any_data() {
            return false;
        }
        if self.append(&snapshot).is_ok() {
            self.last_recorded = Some(now);
            true
        } else {
            false
        }
    }

    fn is_due(&self, now: Instant) -> bool {
        match self.last_recorded {
            None => true,
            Some(last) => now.duration_since(last) >= self.min_interval,
        }
    }

    fn append(&mut self, snapshot: &UsageSnapshot) -> Result<(), String> {
        let path = self
            .path
            .clone()
            .ok_or_else(|| "history buffer path unavailable".to_string())?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create history dir: {e}"))?;
        }
        let line = to_jsonl_line(snapshot).map_err(|e| format!("failed to serialize: {e}"))?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("failed to open history buffer: {e}"))?;
        writeln!(file, "{line}").map_err(|e| format!("failed to append history: {e}"))?;

        self.appends_since_prune += 1;
        if self.appends_since_prune >= self.prune_every {
            self.appends_since_prune = 0;
            // Pruning is best-effort: a failure here must not drop the snapshot
            // we just recorded.
            let _ = prune_file(&path, self.max_lines);
        }
        Ok(())
    }
}

/// Reads the buffer, drops the oldest lines past `max_lines`, and rewrites it
/// atomically. Only called from the single event-loop thread, so there are no
/// concurrent writers to race with.
fn prune_file(path: &Path, max_lines: usize) -> Result<(), String> {
    let content =
        std::fs::read_to_string(path).map_err(|e| format!("failed to read history: {e}"))?;
    let lines: Vec<String> = content.lines().map(str::to_string).collect();
    if lines.len() <= max_lines {
        return Ok(());
    }
    let kept = trim_to_capacity(lines, max_lines);
    let mut body = kept.join("\n");
    body.push('\n');
    write_atomic(path, body.as_bytes())
}

/// Atomic write via a sibling temp file + rename. Mirrors `config::write_atomic`.
fn write_atomic(path: &Path, content: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "cannot find history buffer parent".to_string())?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".ccrw-history.")
        .tempfile_in(parent)
        .map_err(|e| format!("failed to create history temp file: {e}"))?;
    tmp.write_all(content)
        .map_err(|e| format!("failed to write history temp file: {e}"))?;
    tmp.as_file_mut()
        .sync_all()
        .map_err(|e| format!("failed to sync history temp file: {e}"))?;
    tmp.persist(path)
        .map_err(|e| format!("failed to replace history buffer: {}", e.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api(five: Option<u32>, week: Option<u32>, is_live: bool) -> api_client::ApiRateLimitData {
        api_client::ApiRateLimitData {
            five_hour_percent: five,
            seven_day_percent: week,
            is_live,
            ..Default::default()
        }
    }

    fn codex(
        five: Option<u32>,
        week: Option<u32>,
        is_live: bool,
    ) -> codex_rate::CodexRateLimitData {
        codex_rate::CodexRateLimitData {
            five_hour_percent: five,
            seven_day_percent: week,
            five_hour_resets_at: None,
            seven_day_resets_at: None,
            plan_label: None,
            is_live,
            last_updated_at: None,
        }
    }

    #[test]
    fn capture_maps_all_source_fields() {
        let api = api(Some(30), Some(12), true);
        let codex = codex(Some(80), Some(5), false);

        let snap = UsageSnapshot::capture(&api, Some(&codex), "2026-05-27T04:00:00Z");

        assert_eq!(snap.ts, "2026-05-27T04:00:00Z");
        assert_eq!(snap.claude_5h, Some(30));
        assert_eq!(snap.claude_week, Some(12));
        assert_eq!(snap.codex_5h, Some(80));
        assert_eq!(snap.codex_week, Some(5));
        assert!(snap.claude_live);
        assert!(!snap.codex_live);
    }

    #[test]
    fn capture_without_codex_leaves_codex_fields_none() {
        let api = api(Some(50), None, true);

        let snap = UsageSnapshot::capture(&api, None, "2026-05-27T04:00:00Z");

        assert_eq!(snap.claude_5h, Some(50));
        assert_eq!(snap.codex_5h, None);
        assert!(!snap.codex_live);
    }

    #[test]
    fn has_any_data_detects_empty_snapshot() {
        let empty = UsageSnapshot::capture(&api(None, None, false), None, "t");
        assert!(!empty.has_any_data());

        let filled = UsageSnapshot::capture(&api(None, Some(1), false), None, "t");
        assert!(filled.has_any_data());
    }

    #[test]
    fn jsonl_line_round_trips_and_omits_absent_fields() {
        let snap = UsageSnapshot::capture(&api(Some(42), None, true), None, "2026-05-27T04:00:00Z");

        let line = to_jsonl_line(&snap).unwrap();
        assert!(!line.contains('\n'));
        // Absent percentages are skipped to keep the buffer compact.
        assert!(!line.contains("claude_week"));
        assert!(!line.contains("codex_5h"));

        let parsed: UsageSnapshot = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, snap);
    }

    #[test]
    fn trim_keeps_newest_lines() {
        let lines = vec!["a".into(), "b".into(), "c".into(), "d".into()];
        assert_eq!(trim_to_capacity(lines.clone(), 2), vec!["c", "d"]);
        assert_eq!(trim_to_capacity(lines.clone(), 4), lines);
        assert_eq!(trim_to_capacity(lines, 10).len(), 4);
    }

    #[test]
    fn maybe_record_writes_then_throttles_until_interval() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history-buffer.jsonl");
        let mut recorder =
            HistoryRecorder::with_settings(Some(path.clone()), Duration::from_secs(30), 100, 256);
        let t0 = Instant::now();
        let api = api(Some(10), None, true);

        assert!(recorder.maybe_record(&api, None, t0, "t0"));
        // Within the throttle window: skipped.
        assert!(!recorder.maybe_record(&api, None, t0 + Duration::from_secs(5), "t1"));
        // After the interval: recorded again.
        assert!(recorder.maybe_record(&api, None, t0 + Duration::from_secs(30), "t2"));

        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content.lines().count(), 2);
    }

    #[test]
    fn maybe_record_skips_empty_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history-buffer.jsonl");
        let mut recorder =
            HistoryRecorder::with_settings(Some(path.clone()), Duration::from_secs(0), 100, 256);

        // No source data -> not recorded, and the throttle clock is not armed.
        assert!(!recorder.maybe_record(&api(None, None, false), None, Instant::now(), "t"));
        assert!(!path.exists());
    }

    #[test]
    fn append_prunes_to_capacity_after_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history-buffer.jsonl");
        // max_lines=3, prune_every=2: prune fires on every 2nd append.
        let mut recorder =
            HistoryRecorder::with_settings(Some(path.clone()), Duration::from_secs(0), 3, 2);
        let api = api(Some(7), None, true);

        let base = Instant::now();
        for i in 0..6 {
            // Distinct timestamps far enough apart to clear the 0s throttle.
            assert!(recorder.maybe_record(
                &api,
                None,
                base + Duration::from_secs(i),
                format!("t{i}")
            ));
        }

        let content = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 3, "buffer must be capped at max_lines");
        // Newest entries are retained.
        assert!(lines.last().unwrap().contains("\"ts\":\"t5\""));
    }
}
