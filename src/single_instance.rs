use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub struct SingleInstanceGuard {
    _lock_file: File,
}

pub fn acquire() -> Result<Option<SingleInstanceGuard>, String> {
    let guard = acquire_at(lock_path())?;
    if guard.is_some() {
        // Only reap a legacy instance once we actually hold the new lock.
        terminate_legacy_instance(&legacy_pid_path());
    }
    Ok(guard)
}

fn acquire_at(lock_path: PathBuf) -> Result<Option<SingleInstanceGuard>, String> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create lock dir failed: {}", e))?;
    }

    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("open lock file failed: {}", e))?;

    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            return Ok(None);
        }
        return Err(format!("lock file failed: {}", err));
    }

    file.set_len(0)
        .map_err(|e| format!("truncate lock file failed: {}", e))?;
    writeln!(file, "{}", std::process::id())
        .map_err(|e| format!("write lock file failed: {}", e))?;

    Ok(Some(SingleInstanceGuard { _lock_file: file }))
}

fn lock_path() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ccrw")
        .join("ccrw.lock")
}

/// Path used by the legacy (<=0.13.3) pid-file single-instance guard.
fn legacy_pid_path() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ccrw.pid")
}

/// Terminate a legacy (<=0.13.3) instance that relied on the old pid-file guard.
///
/// The pre-flock guard wrote its PID to `~/Library/Caches/ccrw.pid` and never
/// took the flock lock, so a new (flock-based) instance cannot detect it via the
/// lock alone. Without this, upgrading from the pid-file era leaves both the old
/// and new processes running with two menu bar icons (issue #21). We only reap it
/// after we hold the new lock, and we never signal our own PID.
fn terminate_legacy_instance(pid_path: &Path) {
    let Ok(content) = fs::read_to_string(pid_path) else {
        return;
    };
    let Ok(pid) = content.trim().parse::<i32>() else {
        // Unparseable pid file: clean up the stale artifact and move on.
        let _ = fs::remove_file(pid_path);
        return;
    };
    let my_pid = std::process::id() as i32;
    if pid <= 0 || pid == my_pid {
        return;
    }
    // SAFETY: `kill(pid, 0)` only probes for the process's existence and
    // `SIGTERM` requests a graceful exit. Neither call has memory-safety
    // implications.
    unsafe {
        if libc::kill(pid, 0) == 0 {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    let _ = fs::remove_file(pid_path);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_returns_none_while_guard_is_alive() {
        let path = test_lock_path("second-acquire");
        let first = acquire_at(path.clone()).unwrap();
        assert!(first.is_some());

        let second = acquire_at(path).unwrap();
        assert!(second.is_none());
    }

    #[test]
    fn acquire_succeeds_again_after_guard_is_dropped() {
        let path = test_lock_path("drop-acquire");
        let first = acquire_at(path.clone()).unwrap();
        assert!(first.is_some());
        drop(first);

        let second = acquire_at(path).unwrap();
        assert!(second.is_some());
    }

    fn test_lock_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ccrw-{}-{}.lock", name, std::process::id()))
    }

    #[test]
    fn terminate_legacy_instance_removes_stale_pid_file() {
        let path =
            std::env::temp_dir().join(format!("ccrw-legacy-stale-{}.pid", std::process::id()));
        // 2147483646 is a valid i32 PID that is effectively never alive.
        std::fs::write(&path, "2147483646\n").unwrap();

        terminate_legacy_instance(&path);

        assert!(!path.exists(), "stale legacy pid file should be removed");
    }

    #[test]
    fn terminate_legacy_instance_never_targets_self() {
        let path =
            std::env::temp_dir().join(format!("ccrw-legacy-self-{}.pid", std::process::id()));
        std::fs::write(&path, std::process::id().to_string()).unwrap();

        terminate_legacy_instance(&path);

        assert!(path.exists(), "own pid must be left untouched");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn terminate_legacy_instance_tolerates_missing_and_garbage() {
        let missing =
            std::env::temp_dir().join(format!("ccrw-legacy-missing-{}.pid", std::process::id()));
        let _ = std::fs::remove_file(&missing);
        terminate_legacy_instance(&missing); // must not panic

        let garbage =
            std::env::temp_dir().join(format!("ccrw-legacy-garbage-{}.pid", std::process::id()));
        std::fs::write(&garbage, "not-a-pid").unwrap();
        terminate_legacy_instance(&garbage);
        assert!(
            !garbage.exists(),
            "unparseable legacy pid file should be removed"
        );
    }
}
