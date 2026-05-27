//! On-disk queue of aggregated [`HistoryBucket`]s awaiting a future cloud sync
//! (#6). Stored as JSONL, separate from the raw history buffer. The file holds
//! no secrets — only usage percentages and timestamps — so corrupt lines are
//! skipped on read.
//!
//! Tested building block for the cloud-sync phase; intentionally NOT yet wired
//! into any code path, per the local-first plan from the design review. Marked
//! `allow(dead_code)` until the sync client lands.

use std::io::Write;
use std::path::PathBuf;

use crate::atomic_file::write_atomic;
use crate::history::{HistoryBucket, config_subpath};

const OUTBOX_FILE_NAME: &str = "history-outbox.jsonl";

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

    /// Appends buckets as JSONL lines. Best-effort per line: on a serialization
    /// error mid-batch, lines already written remain (and read back fine).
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{BUCKET_1HOUR_SEC, BUCKET_5MIN_SEC};

    fn bucket(granularity_sec: i64, bucket_start: i64, claude_5h: Option<u32>) -> HistoryBucket {
        HistoryBucket {
            bucket_start,
            granularity_sec,
            observed_at: "2026-05-27T04:00:00Z".into(),
            claude_5h,
            claude_week: None,
            codex_5h: None,
            codex_week: None,
        }
    }

    #[test]
    fn append_read_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = SyncOutbox::new(dir.path().join("outbox.jsonl"));
        let buckets = vec![bucket(BUCKET_5MIN_SEC, 300, Some(10))];

        outbox.append(&buckets).unwrap();
        assert_eq!(outbox.read_pending(), buckets);
    }

    #[test]
    fn read_skips_corrupt_lines_and_counts_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.jsonl");
        let good = serde_json::to_string(&bucket(BUCKET_5MIN_SEC, 300, Some(5))).unwrap();
        std::fs::write(&path, format!("{good}\nnot json\n{good}\n")).unwrap();

        let outbox = SyncOutbox::new(path);
        let (pending, corrupt) = outbox.read_with_diagnostics();
        assert_eq!(pending.len(), 2);
        assert_eq!(corrupt, 1);
    }

    #[test]
    fn ack_removes_through_hwm_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = SyncOutbox::new(dir.path().join("outbox.jsonl"));
        outbox
            .append(&[
                bucket(BUCKET_5MIN_SEC, 0, Some(1)),
                bucket(BUCKET_5MIN_SEC, 300, Some(1)),
                bucket(BUCKET_5MIN_SEC, 600, Some(1)),
            ])
            .unwrap();

        // Ack through bucket_start=300 (partial sync of the first two).
        outbox.ack_through(BUCKET_5MIN_SEC, 300).unwrap();

        let pending = outbox.read_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].bucket_start, 600);
    }

    #[test]
    fn ack_only_affects_matching_granularity() {
        let dir = tempfile::tempdir().unwrap();
        let outbox = SyncOutbox::new(dir.path().join("outbox.jsonl"));
        let hour = bucket(BUCKET_1HOUR_SEC, 0, Some(2));
        outbox
            .append(&[bucket(BUCKET_5MIN_SEC, 300, Some(1)), hour.clone()])
            .unwrap();

        // Ack all 5-min buckets; the 1-hour bucket must survive.
        outbox.ack_through(BUCKET_5MIN_SEC, i64::MAX).unwrap();

        assert_eq!(outbox.read_pending(), vec![hour]);
    }

    #[test]
    fn ack_clearing_all_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.jsonl");
        let outbox = SyncOutbox::new(path.clone());
        outbox
            .append(&[bucket(BUCKET_5MIN_SEC, 0, Some(1))])
            .unwrap();

        outbox.ack_through(BUCKET_5MIN_SEC, i64::MAX).unwrap();

        assert!(!path.exists());
        assert!(outbox.read_pending().is_empty());
    }
}
