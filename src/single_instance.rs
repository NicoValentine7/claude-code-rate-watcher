use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

pub struct SingleInstanceGuard {
    _lock_file: File,
}

pub fn acquire() -> Result<Option<SingleInstanceGuard>, String> {
    acquire_at(lock_path())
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
}
