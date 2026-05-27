use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

const MAX_LOG_BYTES: u64 = 1_048_576;
static WRITE_LOCK: Mutex<()> = Mutex::new(());

pub fn init() {
    event(format!(
        "app.start version={} pid={} exe={}",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        current_exe()
    ));
    event(format!("diagnostics.log_path path={}", log_path_display()));
}

pub fn log_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| {
        home.join("Library")
            .join("Logs")
            .join("Claude Code Rate Watcher")
            .join("ccrw.log")
    })
}

pub fn log_path_display() -> String {
    log_path()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "<unavailable>".to_string())
}

pub fn event(message: impl AsRef<str>) {
    let Some(path) = log_path() else {
        eprintln!("[diagnostics] log path unavailable: {}", message.as_ref());
        return;
    };

    let _guard = WRITE_LOCK.lock().ok();
    let Some(parent) = path.parent() else {
        return;
    };

    if fs::create_dir_all(parent).is_err() {
        return;
    }
    rotate_if_needed(&path);

    let line = format!(
        "{} pid={} {}\n",
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        std::process::id(),
        one_line(message.as_ref())
    );

    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(line.as_bytes());
    }
}

pub fn preview(value: &str, max_chars: usize) -> String {
    let mut out = one_line(value);
    if out.chars().count() > max_chars {
        out = out.chars().take(max_chars).collect();
        out.push_str("...");
    }
    out
}

fn rotate_if_needed(path: &PathBuf) {
    let Ok(metadata) = fs::metadata(path) else {
        return;
    };
    if metadata.len() <= MAX_LOG_BYTES {
        return;
    }

    let rotated = path.with_extension("log.1");
    let _ = fs::remove_file(&rotated);
    let _ = fs::rename(path, rotated);
}

fn current_exe() -> String {
    std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string())
}

fn one_line(value: &str) -> String {
    value
        .replace('\r', "\\r")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_truncates_on_char_boundaries() {
        assert_eq!(preview("abc\ndef", 20), "abc\\ndef");
        assert_eq!(preview("あいうえお", 3), "あいう...");
    }
}
