//! Shared atomic file replacement.
//!
//! Writes `content` to a sibling temp file, fsyncs it, renames it over the
//! target, then fsyncs the parent directory so the rename survives a crash.
//! `tempfile` creates the temp file with `0600`, which `persist` preserves, so
//! atomically-written files are owner-only by default.

use std::io::Write;
use std::path::Path;

/// Atomically replaces `path` with `content`. Durable across crashes (the
/// parent directory is fsynced after the rename).
pub(crate) fn write_atomic(path: &Path, content: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "cannot find file parent".to_string())?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".ccrw-tmp.")
        .tempfile_in(parent)
        .map_err(|e| format!("failed to create temp file: {e}"))?;
    tmp.write_all(content)
        .map_err(|e| format!("failed to write temp file: {e}"))?;
    tmp.as_file_mut()
        .sync_all()
        .map_err(|e| format!("failed to sync temp file: {e}"))?;
    tmp.persist(path)
        .map_err(|e| format!("failed to replace file: {}", e.error))?;
    // Best-effort durability for the rename itself.
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_replaces_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.txt");

        write_atomic(&path, b"first").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");

        // Replacing keeps the latest content, no leftover temp files.
        write_atomic(&path, b"second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");

        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".ccrw-tmp."))
            .collect();
        assert!(leftovers.is_empty(), "temp files must not linger");
    }
}
