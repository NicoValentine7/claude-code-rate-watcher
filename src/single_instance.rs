use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Grace period after SIGTERM-ing an older instance before retrying the lock.
const OLDER_INSTANCE_REAP_GRACE: Duration = Duration::from_millis(300);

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

    let mut reaped_older = false;
    loop {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("open lock file failed: {}", e))?;

        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            file.set_len(0)
                .map_err(|e| format!("truncate lock file failed: {}", e))?;
            // Record PID and version so a newer instance can take over from us.
            writeln!(file, "{}", std::process::id())
                .map_err(|e| format!("write lock file failed: {}", e))?;
            writeln!(file, "{}", CURRENT_VERSION)
                .map_err(|e| format!("write lock file failed: {}", e))?;
            return Ok(Some(SingleInstanceGuard { _lock_file: file }));
        }

        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::WouldBlock {
            return Err(format!("lock file failed: {}", err));
        }

        // The lock is held by another instance. If it advertises an older
        // version, terminate it once and retry so a `brew upgrade` takes effect
        // without a manual kill. For same/newer/unknown holders, defer to it.
        if reaped_older {
            return Ok(None);
        }
        match read_lock_holder(&lock_path) {
            Some((pid, version))
                if pid != std::process::id() as i32 && holder_is_older(&version) =>
            {
                terminate_pid(pid);
                reaped_older = true;
                std::thread::sleep(OLDER_INSTANCE_REAP_GRACE);
            }
            _ => return Ok(None),
        }
    }
}

fn lock_path() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ccrw")
        .join("ccrw.lock")
}

/// Read the `(pid, version)` recorded by the current lock holder. Returns `None`
/// for a legacy lock file that only contains a PID (<=0.13.6) or any malformed
/// content, so callers treat the holder's version as unknown.
fn read_lock_holder(lock_path: &Path) -> Option<(i32, String)> {
    let content = fs::read_to_string(lock_path).ok()?;
    let mut lines = content.lines();
    let pid = lines.next()?.trim().parse::<i32>().ok()?;
    let version = lines.next()?.trim().to_string();
    if version.is_empty() {
        return None;
    }
    Some((pid, version))
}

/// True only when `holder` parses as a semver strictly older than this build.
/// Unparseable, equal, or newer versions return false so we never reap them.
fn holder_is_older(holder: &str) -> bool {
    match (
        semver::Version::parse(holder),
        semver::Version::parse(CURRENT_VERSION),
    ) {
        (Ok(holder), Ok(current)) => holder < current,
        _ => false,
    }
}

/// SIGTERM another process, skipping invalid PIDs and our own PID.
fn terminate_pid(pid: i32) {
    if pid <= 0 || pid == std::process::id() as i32 {
        return;
    }
    // SAFETY: `kill(pid, 0)` only probes existence; `SIGTERM` requests a
    // graceful exit. Neither call has memory-safety implications.
    unsafe {
        if libc::kill(pid, 0) == 0 {
            libc::kill(pid, libc::SIGTERM);
        }
    }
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
    if pid <= 0 || pid == std::process::id() as i32 {
        return;
    }
    terminate_pid(pid);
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

    #[test]
    fn holder_is_older_compares_semver_against_current() {
        assert!(holder_is_older("0.0.1"));
        assert!(!holder_is_older(CURRENT_VERSION));
        assert!(!holder_is_older("999.0.0"));
        assert!(!holder_is_older("not-a-version"));
        assert!(!holder_is_older(""));
    }

    #[test]
    fn read_lock_holder_parses_pid_and_version() {
        let path = std::env::temp_dir().join(format!("ccrw-holder-{}.lock", std::process::id()));
        std::fs::write(&path, "12345\n0.13.5\n").unwrap();

        let (pid, version) = read_lock_holder(&path).unwrap();
        assert_eq!(pid, 12345);
        assert_eq!(version, "0.13.5");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_lock_holder_rejects_legacy_pid_only_lock() {
        // 0.13.4–0.13.6 wrote only the PID; treat that as version-unknown.
        let path =
            std::env::temp_dir().join(format!("ccrw-holder-legacy-{}.lock", std::process::id()));
        std::fs::write(&path, "12345\n").unwrap();

        assert!(read_lock_holder(&path).is_none());

        let _ = std::fs::remove_file(&path);
    }
}
