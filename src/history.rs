//! Local usage-history recording + aggregation (#6, Phase 1 / PR1).
//!
//! All building blocks here are fully offline and intentionally NOT wired to
//! any network — that is a later phase. Per the Pro design review, only
//! aggregated buckets (5-min / 1-hour), never raw 30s rows, should ever be
//! synced to the cloud, because billing/limits scale with written rows.
//!
//! Pieces:
//! - [`HistorySample`]: a raw point-in-time capture, recorded every ~30s.
//! - [`HistoryRecorder`]: appends raw samples to a ~7-day JSONL ring buffer.
//! - [`bucketize`] + [`HistoryBucket`]: aggregate raw samples into time buckets,
//!   taking the most recent non-null reading per field.
//! - [`SyncOutbox`]: on-disk queue of buckets awaiting a future sync, with
//!   append / read (corrupt-line tolerant) / ack.
//!
//! Recording runs only on the single event-loop thread, so file access needs no
//! cross-thread locking.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::{api_client, codex_rate};

/// Minimum wall-clock gap between two recorded raw samples. Kept just under the
/// 30s UI tick so a normal tick is never skipped by scheduling jitter, while
/// bursty callers (e.g. file-change refreshes) cannot flood the buffer.
const MIN_RECORD_INTERVAL: Duration = Duration::from_secs(25);

/// Maximum raw sample lines retained on disk. At ~1 line / 30s this is ~7 days
/// of raw history before the oldest lines are pruned. Long-range history is
/// meant to live as aggregated buckets, not raw samples.
const MAX_BUFFER_LINES: usize = 20_160;

/// How many appends trigger a prune pass. Amortizes the O(n) rewrite cost
/// (~every 2 hours at the 30s cadence) instead of rewriting on every append.
const PRUNE_EVERY: u32 = 256;

const BUFFER_FILE_NAME: &str = "history-buffer.jsonl";
const OUTBOX_FILE_NAME: &str = "history-outbox.jsonl";

/// Bucket granularities in seconds: 5 minutes for recent detail, 1 hour for
/// longer ranges.
pub const BUCKET_5MIN_SEC: i64 = 300;
/// Hourly granularity. Tested building block for the future long-range view /
/// cloud sync; not yet wired into the binary.
#[allow(dead_code)]
pub const BUCKET_1HOUR_SEC: i64 = 3_600;

const MAX_PERCENT: u32 = 100;

/// Clamps a utilization percentage into `0..=100`. Defensive against an
/// upstream source ever reporting an out-of-range value.
fn clamp_percent(value: Option<u32>) -> Option<u32> {
    value.map(|v| v.min(MAX_PERCENT))
}

/// Parses an RFC 3339 timestamp into epoch seconds, or `None` if unparseable.
fn parse_epoch(rfc3339: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .ok()
        .map(|dt| dt.timestamp())
}

/// A single raw point-in-time capture of rate-limit utilization across sources.
///
/// Percentages are `Option` because a source may be unauthenticated, missing,
/// or not yet loaded. Absent fields are omitted from the JSON line to keep the
/// buffer compact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySample {
    /// RFC 3339 (UTC) timestamp of when the client observed this sample.
    pub observed_at: String,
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

impl HistorySample {
    /// Builds a sample from the current source data using the provided
    /// timestamp. Percentages are clamped to `0..=100`. Time is injected so the
    /// core logic stays deterministic and testable.
    pub fn capture(
        api_data: &api_client::ApiRateLimitData,
        codex_data: Option<&codex_rate::CodexRateLimitData>,
        observed_at: impl Into<String>,
    ) -> Self {
        Self {
            observed_at: observed_at.into(),
            claude_5h: clamp_percent(api_data.five_hour_percent),
            claude_week: clamp_percent(api_data.seven_day_percent),
            codex_5h: clamp_percent(codex_data.and_then(|data| data.five_hour_percent)),
            codex_week: clamp_percent(codex_data.and_then(|data| data.seven_day_percent)),
            claude_live: api_data.is_live,
            codex_live: codex_data.is_some_and(|data| data.is_live),
        }
    }

    /// True when at least one source reported a usable percentage. Empty
    /// samples are not worth persisting.
    pub fn has_any_data(&self) -> bool {
        self.claude_5h.is_some()
            || self.claude_week.is_some()
            || self.codex_5h.is_some()
            || self.codex_week.is_some()
    }
}

/// An aggregated bucket over a time window. Each percentage is the most recent
/// non-null reading observed within the window (a later null never erases an
/// earlier reading). `received_at` is intentionally absent — it is assigned
/// server-side on ingest in a future phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryBucket {
    /// Epoch seconds at the start of the window (floored to `granularity_sec`).
    pub bucket_start: i64,
    /// Window size in seconds (e.g. 300 or 3600).
    pub granularity_sec: i64,
    /// RFC 3339 timestamp of the most recent sample folded into this bucket.
    pub observed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_5h: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_week: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_5h: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_week: Option<u32>,
}

/// Aggregates raw samples into buckets of `granularity_sec`.
///
/// Within a bucket, each percentage field independently takes the value from
/// the most recent sample that has a non-null value for it, so a later null
/// does not overwrite an earlier reading. `observed_at` is the latest sample
/// timestamp in the bucket. Samples with unparseable timestamps are skipped.
/// Returned buckets are sorted ascending by `bucket_start`.
pub fn bucketize(samples: &[HistorySample], granularity_sec: i64) -> Vec<HistoryBucket> {
    if granularity_sec <= 0 {
        return Vec::new();
    }

    let mut groups: BTreeMap<i64, Vec<(i64, &HistorySample)>> = BTreeMap::new();
    for sample in samples {
        let Some(epoch) = parse_epoch(&sample.observed_at) else {
            continue;
        };
        let bucket_start = epoch - epoch.rem_euclid(granularity_sec);
        groups
            .entry(bucket_start)
            .or_default()
            .push((epoch, sample));
    }

    groups
        .into_iter()
        .map(|(bucket_start, mut items)| {
            items.sort_by_key(|(epoch, _)| *epoch);
            let mut bucket = HistoryBucket {
                bucket_start,
                granularity_sec,
                observed_at: String::new(),
                claude_5h: None,
                claude_week: None,
                codex_5h: None,
                codex_week: None,
            };
            for (_, sample) in &items {
                bucket.observed_at = sample.observed_at.clone();
                if sample.claude_5h.is_some() {
                    bucket.claude_5h = sample.claude_5h;
                }
                if sample.claude_week.is_some() {
                    bucket.claude_week = sample.claude_week;
                }
                if sample.codex_5h.is_some() {
                    bucket.codex_5h = sample.codex_5h;
                }
                if sample.codex_week.is_some() {
                    bucket.codex_week = sample.codex_week;
                }
            }
            bucket
        })
        .collect()
}

/// Serializes a sample to a single compact JSON line (no trailing newline).
pub fn to_jsonl_line(sample: &HistorySample) -> Result<String, serde_json::Error> {
    serde_json::to_string(sample)
}

/// Reads up to `limit` most-recent raw samples from `path`, skipping corrupt
/// lines. Used by the popover chart. Returns oldest-first.
pub fn read_recent_samples(path: &Path, limit: usize) -> Vec<HistorySample> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut samples: Vec<HistorySample> = content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<HistorySample>(line).ok())
        .collect();
    if samples.len() > limit {
        samples = samples.split_off(samples.len() - limit);
    }
    samples
}

/// Reads the on-disk raw buffer and returns it aggregated into 5-minute buckets
/// for the popover chart. Returns empty when the buffer is unavailable or empty.
pub fn recent_buckets_5min() -> Vec<HistoryBucket> {
    let Some(path) = buffer_path() else {
        return Vec::new();
    };
    let samples = read_recent_samples(&path, MAX_BUFFER_LINES);
    bucketize(&samples, BUCKET_5MIN_SEC)
}

/// Default raw buffer path: `<config_dir>/claude-code-rate-watcher/history-buffer.jsonl`.
/// Mirrors the `config.rs` path convention.
pub fn buffer_path() -> Option<PathBuf> {
    config_subpath(BUFFER_FILE_NAME)
}

fn config_subpath(file_name: &str) -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("claude-code-rate-watcher").join(file_name))
}

/// Returns the newest `max` lines, dropping the oldest when over capacity.
fn trim_to_capacity(lines: Vec<String>, max: usize) -> Vec<String> {
    let len = lines.len();
    if len <= max {
        return lines;
    }
    lines.into_iter().skip(len - max).collect()
}

/// Throttled appender for raw usage samples backed by an on-disk JSONL ring.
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
            buffer_path(),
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

    /// Records a sample when the throttle interval has elapsed and at least one
    /// source has data. Returns `true` only when a line was written.
    pub fn maybe_record(
        &mut self,
        api_data: &api_client::ApiRateLimitData,
        codex_data: Option<&codex_rate::CodexRateLimitData>,
        now: Instant,
        observed_at: impl Into<String>,
    ) -> bool {
        if !self.is_due(now) {
            return false;
        }
        let sample = HistorySample::capture(api_data, codex_data, observed_at);
        if !sample.has_any_data() {
            return false;
        }
        if self.append(&sample).is_ok() {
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

    fn append(&mut self, sample: &HistorySample) -> Result<(), String> {
        let path = self
            .path
            .clone()
            .ok_or_else(|| "history buffer path unavailable".to_string())?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create history dir: {e}"))?;
        }
        let line = to_jsonl_line(sample).map_err(|e| format!("failed to serialize: {e}"))?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("failed to open history buffer: {e}"))?;
        writeln!(file, "{line}").map_err(|e| format!("failed to append history: {e}"))?;

        self.appends_since_prune += 1;
        if self.appends_since_prune >= self.prune_every {
            self.appends_since_prune = 0;
            // Pruning is best-effort: a failure here must not drop the sample
            // we just recorded.
            let _ = prune_file(&path, self.max_lines);
        }
        Ok(())
    }
}

/// On-disk queue of aggregated buckets awaiting a future cloud sync. Stored as
/// JSONL, separate from the raw buffer. Not wired to any network in this phase.
/// The file contains no secrets, so corrupt lines are skipped on read.
///
/// Tested building block for the cloud-sync phase (#6); intentionally not yet
/// connected to any code path, per the local-first PR1 plan from the design
/// review.
#[allow(dead_code)]
#[derive(Debug)]
pub struct SyncOutbox {
    path: PathBuf,
}

#[allow(dead_code)]
impl SyncOutbox {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Default outbox path next to `config.json`.
    pub fn default_path() -> Option<PathBuf> {
        config_subpath(OUTBOX_FILE_NAME)
    }

    /// Appends buckets as JSONL lines.
    pub fn append(&self, buckets: &[HistoryBucket]) -> Result<(), String> {
        if buckets.is_empty() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create outbox dir: {e}"))?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| format!("failed to open outbox: {e}"))?;
        for bucket in buckets {
            let line = serde_json::to_string(bucket)
                .map_err(|e| format!("failed to serialize bucket: {e}"))?;
            writeln!(file, "{line}").map_err(|e| format!("failed to append outbox: {e}"))?;
        }
        Ok(())
    }

    /// Reads all pending buckets, skipping corrupt lines.
    pub fn read_pending(&self) -> Vec<HistoryBucket> {
        self.read_with_diagnostics().0
    }

    /// Reads pending buckets and the count of corrupt lines that were skipped.
    pub fn read_with_diagnostics(&self) -> (Vec<HistoryBucket>, usize) {
        let Ok(content) = std::fs::read_to_string(&self.path) else {
            return (Vec::new(), 0);
        };
        let mut ok = Vec::new();
        let mut corrupt = 0usize;
        for line in content.lines() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<HistoryBucket>(line) {
                Ok(bucket) => ok.push(bucket),
                Err(_) => corrupt += 1,
            }
        }
        (ok, corrupt)
    }

    /// Acknowledges (removes) every bucket of `granularity_sec` whose
    /// `bucket_start` is `<= bucket_start_hwm`, keeping the rest. Used after a
    /// successful (possibly partial) sync. Rewrites the file atomically.
    pub fn ack_through(&self, granularity_sec: i64, bucket_start_hwm: i64) -> Result<(), String> {
        let (pending, _) = self.read_with_diagnostics();
        let survivors: Vec<HistoryBucket> = pending
            .into_iter()
            .filter(|bucket| {
                !(bucket.granularity_sec == granularity_sec
                    && bucket.bucket_start <= bucket_start_hwm)
            })
            .collect();
        self.rewrite(&survivors)
    }

    fn rewrite(&self, buckets: &[HistoryBucket]) -> Result<(), String> {
        if buckets.is_empty() {
            if self.path.exists() {
                std::fs::remove_file(&self.path)
                    .map_err(|e| format!("failed to clear outbox: {e}"))?;
            }
            return Ok(());
        }
        let mut body = String::new();
        for bucket in buckets {
            body.push_str(
                &serde_json::to_string(bucket).map_err(|e| format!("failed to serialize: {e}"))?,
            );
            body.push('\n');
        }
        write_atomic(&self.path, body.as_bytes())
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
        .ok_or_else(|| "cannot find buffer parent".to_string())?;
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

    fn sample(
        observed_at: &str,
        c5: Option<u32>,
        cw: Option<u32>,
        x5: Option<u32>,
    ) -> HistorySample {
        HistorySample {
            observed_at: observed_at.to_string(),
            claude_5h: c5,
            claude_week: cw,
            codex_5h: x5,
            codex_week: None,
            claude_live: true,
            codex_live: false,
        }
    }

    #[test]
    fn capture_maps_all_source_fields() {
        let snap = HistorySample::capture(
            &api(Some(30), Some(12), true),
            Some(&codex(Some(80), Some(5), false)),
            "2026-05-27T04:00:00Z",
        );

        assert_eq!(snap.observed_at, "2026-05-27T04:00:00Z");
        assert_eq!(snap.claude_5h, Some(30));
        assert_eq!(snap.claude_week, Some(12));
        assert_eq!(snap.codex_5h, Some(80));
        assert_eq!(snap.codex_week, Some(5));
        assert!(snap.claude_live);
        assert!(!snap.codex_live);
    }

    #[test]
    fn capture_clamps_percentages_over_100() {
        let snap = HistorySample::capture(&api(Some(150), Some(101), true), None, "t");
        assert_eq!(snap.claude_5h, Some(100));
        assert_eq!(snap.claude_week, Some(100));
    }

    #[test]
    fn capture_without_codex_leaves_codex_fields_none() {
        let snap = HistorySample::capture(&api(Some(50), None, true), None, "t");
        assert_eq!(snap.claude_5h, Some(50));
        assert_eq!(snap.codex_5h, None);
        assert!(!snap.codex_live);
    }

    #[test]
    fn has_any_data_detects_empty_sample() {
        assert!(!HistorySample::capture(&api(None, None, false), None, "t").has_any_data());
        assert!(HistorySample::capture(&api(None, Some(1), false), None, "t").has_any_data());
    }

    #[test]
    fn jsonl_line_round_trips_and_omits_absent_fields() {
        let snap = HistorySample::capture(&api(Some(42), None, true), None, "2026-05-27T04:00:00Z");

        let line = to_jsonl_line(&snap).unwrap();
        assert!(!line.contains('\n'));
        assert!(!line.contains("claude_week"));
        assert!(!line.contains("codex_5h"));

        let parsed: HistorySample = serde_json::from_str(&line).unwrap();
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
    fn bucketize_groups_by_window_and_takes_latest_observed_at() {
        // Two samples in the same 5-min window, one in the next window.
        let samples = vec![
            sample("2026-05-27T04:00:10Z", Some(10), None, None),
            sample("2026-05-27T04:02:40Z", Some(20), None, None),
            sample("2026-05-27T04:05:30Z", Some(33), None, None),
        ];

        let buckets = bucketize(&samples, BUCKET_5MIN_SEC);

        assert_eq!(buckets.len(), 2);
        // First window: latest reading (20) and latest observed_at.
        assert_eq!(buckets[0].claude_5h, Some(20));
        assert_eq!(buckets[0].observed_at, "2026-05-27T04:02:40Z");
        assert_eq!(buckets[0].granularity_sec, BUCKET_5MIN_SEC);
        // Second window.
        assert_eq!(buckets[1].claude_5h, Some(33));
        // Sorted ascending by bucket_start.
        assert!(buckets[0].bucket_start < buckets[1].bucket_start);
    }

    #[test]
    fn bucketize_does_not_let_a_later_null_overwrite_earlier_reading() {
        // Later sample has a Codex reading but null Claude; earlier had Claude.
        let samples = vec![
            sample("2026-05-27T04:00:10Z", Some(40), Some(12), None),
            sample("2026-05-27T04:01:10Z", None, None, Some(88)),
        ];

        let buckets = bucketize(&samples, BUCKET_5MIN_SEC);

        assert_eq!(buckets.len(), 1);
        // Claude reading from the earlier sample is preserved.
        assert_eq!(buckets[0].claude_5h, Some(40));
        assert_eq!(buckets[0].claude_week, Some(12));
        // Codex reading from the later sample is taken.
        assert_eq!(buckets[0].codex_5h, Some(88));
    }

    #[test]
    fn bucketize_1hour_collapses_a_whole_hour() {
        let samples = vec![
            sample("2026-05-27T04:05:00Z", Some(10), None, None),
            sample("2026-05-27T04:55:00Z", Some(60), None, None),
        ];

        let buckets = bucketize(&samples, BUCKET_1HOUR_SEC);

        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].claude_5h, Some(60));
        assert_eq!(buckets[0].granularity_sec, BUCKET_1HOUR_SEC);
    }

    #[test]
    fn bucketize_skips_unparseable_timestamps() {
        let samples = vec![
            sample("not-a-timestamp", Some(99), None, None),
            sample("2026-05-27T04:00:10Z", Some(10), None, None),
        ];

        let buckets = bucketize(&samples, BUCKET_5MIN_SEC);

        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].claude_5h, Some(10));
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
        assert!(!recorder.maybe_record(&api, None, t0 + Duration::from_secs(5), "t1"));
        assert!(recorder.maybe_record(&api, None, t0 + Duration::from_secs(30), "t2"));

        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content.lines().count(), 2);
    }

    #[test]
    fn maybe_record_skips_empty_samples() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history-buffer.jsonl");
        let mut recorder =
            HistoryRecorder::with_settings(Some(path.clone()), Duration::from_secs(0), 100, 256);

        assert!(!recorder.maybe_record(&api(None, None, false), None, Instant::now(), "t"));
        assert!(!path.exists());
    }

    #[test]
    fn append_prunes_to_capacity_after_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history-buffer.jsonl");
        let mut recorder =
            HistoryRecorder::with_settings(Some(path.clone()), Duration::from_secs(0), 3, 2);
        let api = api(Some(7), None, true);

        let base = Instant::now();
        for i in 0..6 {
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
        assert!(lines.last().unwrap().contains("\"observed_at\":\"t5\""));
    }

    #[test]
    fn read_recent_samples_limits_and_skips_corrupt_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history-buffer.jsonl");
        let good_a = to_jsonl_line(&sample("2026-05-27T04:00:00Z", Some(1), None, None)).unwrap();
        let good_b = to_jsonl_line(&sample("2026-05-27T04:00:30Z", Some(2), None, None)).unwrap();
        let good_c = to_jsonl_line(&sample("2026-05-27T04:01:00Z", Some(3), None, None)).unwrap();
        std::fs::write(
            &path,
            format!("{good_a}\n{{corrupt\n{good_b}\n\n{good_c}\n"),
        )
        .unwrap();

        let recent = read_recent_samples(&path, 2);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].claude_5h, Some(2));
        assert_eq!(recent[1].claude_5h, Some(3));
    }

    #[test]
    fn outbox_append_read_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = SyncOutbox::new(dir.path().join("outbox.jsonl"));
        let buckets = bucketize(
            &[sample("2026-05-27T04:00:10Z", Some(10), None, None)],
            BUCKET_5MIN_SEC,
        );

        outbox.append(&buckets).unwrap();
        let pending = outbox.read_pending();
        assert_eq!(pending, buckets);
    }

    #[test]
    fn outbox_read_skips_corrupt_lines_and_counts_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.jsonl");
        let good = serde_json::to_string(&HistoryBucket {
            bucket_start: 300,
            granularity_sec: BUCKET_5MIN_SEC,
            observed_at: "2026-05-27T04:00:10Z".into(),
            claude_5h: Some(5),
            claude_week: None,
            codex_5h: None,
            codex_week: None,
        })
        .unwrap();
        std::fs::write(&path, format!("{good}\nnot json\n{good}\n")).unwrap();

        let outbox = SyncOutbox::new(path);
        let (pending, corrupt) = outbox.read_with_diagnostics();
        assert_eq!(pending.len(), 2);
        assert_eq!(corrupt, 1);
    }

    #[test]
    fn outbox_ack_removes_through_hwm_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = SyncOutbox::new(dir.path().join("outbox.jsonl"));
        let mk = |start: i64| HistoryBucket {
            bucket_start: start,
            granularity_sec: BUCKET_5MIN_SEC,
            observed_at: "2026-05-27T04:00:00Z".into(),
            claude_5h: Some(1),
            claude_week: None,
            codex_5h: None,
            codex_week: None,
        };
        outbox.append(&[mk(0), mk(300), mk(600)]).unwrap();

        // Ack through bucket_start=300 (partial sync of the first two).
        outbox.ack_through(BUCKET_5MIN_SEC, 300).unwrap();

        let pending = outbox.read_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].bucket_start, 600);
    }

    #[test]
    fn outbox_ack_only_affects_matching_granularity() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = SyncOutbox::new(dir.path().join("outbox.jsonl"));
        let five = HistoryBucket {
            bucket_start: 300,
            granularity_sec: BUCKET_5MIN_SEC,
            observed_at: "t".into(),
            claude_5h: Some(1),
            claude_week: None,
            codex_5h: None,
            codex_week: None,
        };
        let hour = HistoryBucket {
            bucket_start: 0,
            granularity_sec: BUCKET_1HOUR_SEC,
            observed_at: "t".into(),
            claude_5h: Some(2),
            claude_week: None,
            codex_5h: None,
            codex_week: None,
        };
        outbox.append(&[five, hour.clone()]).unwrap();

        // Ack all 5-min buckets; the 1-hour bucket must survive.
        outbox.ack_through(BUCKET_5MIN_SEC, i64::MAX).unwrap();

        let pending = outbox.read_pending();
        assert_eq!(pending, vec![hour]);
    }
}
