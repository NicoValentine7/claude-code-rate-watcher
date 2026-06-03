use crate::api_client::ApiRateLimitData;
use crate::diagnostics;
use serde::Deserialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const RATE_DATA_FILENAME: &str = "ccrw-rate-data.json";
const HELPER_SCRIPT_FILENAME: &str = "ccrw-statusline.sh";
const HELPER_SCRIPT_MARKER: &str = "# CCRW_STATUSLINE_HELPER_VERSION=3";
const STALE_THRESHOLD: Duration = Duration::from_secs(600); // 10 minutes

#[derive(Deserialize)]
struct StatusLineRateData {
    five_hour_percent: Option<u32>,
    seven_day_percent: Option<u32>,
    five_hour_resets_at: Option<String>,
    seven_day_resets_at: Option<String>,
    timestamp: Option<u64>,
}

/// Path to the rate data file written by the statusline helper script.
pub fn rate_data_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".claude").join(RATE_DATA_FILENAME))
}

/// Path to the helper script.
fn helper_script_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".claude").join(HELPER_SCRIPT_FILENAME))
}

/// Read and parse the statusline rate data file.
/// Returns None if the file doesn't exist, can't be parsed, or is stale.
pub fn read_rate_data() -> Option<ApiRateLimitData> {
    let path = rate_data_path()?;
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) => {
            diagnostics::event(format!(
                "statusline.read failed_read path={} err={}",
                path.display(),
                e
            ));
            return None;
        }
    };
    let data: StatusLineRateData = match serde_json::from_str(&content) {
        Ok(data) => data,
        Err(e) => {
            diagnostics::event(format!(
                "statusline.read failed_parse path={} err={}",
                path.display(),
                e
            ));
            return None;
        }
    };

    // Check staleness via embedded timestamp
    if let Some(ts) = data.timestamp {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if now.saturating_sub(ts) > STALE_THRESHOLD.as_secs() {
            eprintln!(
                "[statusline] Data is stale ({}s old), waiting for fresh statusline data",
                now - ts
            );
            diagnostics::event(format!(
                "statusline.read stale path={} age_secs={}",
                path.display(),
                now - ts
            ));
            return None;
        }
    } else {
        // No timestamp — check file mtime
        if !is_file_fresh(&path) {
            diagnostics::event(format!(
                "statusline.read stale_mtime path={}",
                path.display()
            ));
            return None;
        }
    }

    // Convert resets_at from unix epoch seconds to RFC3339 if it's a pure number
    let convert_resets_at = |s: &Option<String>| -> Option<String> {
        s.as_ref().and_then(|v| {
            if let Ok(epoch) = v.parse::<i64>() {
                let dt = chrono::DateTime::from_timestamp(epoch, 0)?;
                Some(dt.to_rfc3339())
            } else {
                // Already a string (possibly RFC3339), pass through
                Some(v.clone())
            }
        })
    };

    let result = ApiRateLimitData {
        five_hour_percent: data.five_hour_percent,
        seven_day_percent: data.seven_day_percent,
        five_hour_resets_at: convert_resets_at(&data.five_hour_resets_at),
        seven_day_resets_at: convert_resets_at(&data.seven_day_resets_at),
        is_live: true,
        auth_missing: false,
        error_message: None,
        error_detail: None,
        retry_count: 0,
        retry_at: None,
        suggest_relogin: false,
    };
    diagnostics::event(format!(
        "statusline.read success path={} {}",
        path.display(),
        result.diagnostic_summary()
    ));
    Some(result)
}

/// Check if the file was modified within the stale threshold.
fn is_file_fresh(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|mtime| SystemTime::now().duration_since(mtime).unwrap_or_default() < STALE_THRESHOLD)
        .unwrap_or(false)
}

/// Install the helper script and configure Claude Code's settings.json.
/// Returns Ok(true) if newly installed, Ok(false) if already configured.
pub fn install() -> Result<bool, String> {
    let script_path = helper_script_path().ok_or("Cannot find home directory")?;
    let data_path = rate_data_path().ok_or("Cannot find home directory")?;
    let claude_dir = script_path
        .parent()
        .ok_or("Cannot find Claude settings directory")?;
    std::fs::create_dir_all(claude_dir)
        .map_err(|e| format!("Failed to create Claude settings directory: {}", e))?;
    let script_content = helper_script_content(&data_path);

    write_atomic(&script_path, script_content.as_bytes(), Some(0o755))?;

    // Update ~/.claude/settings.json
    configure_settings(&script_path)?;

    diagnostics::event(format!(
        "statusline.install wrote_helper path={}",
        script_path.display()
    ));
    eprintln!(
        "[statusline] Helper script installed at {}",
        script_path.display()
    );
    Ok(true)
}

fn helper_script_content(data_path: &Path) -> String {
    // The Python program is embedded via a *quoted* heredoc (`<<'CCRW_PY'`) so
    // the shell performs no expansion or quote-stripping on it. The previous
    // version wrapped the program in `python3 -c "..."`, which let bash strip
    // the inner double quotes around the `target = "<path>"` literal, turning it
    // into bare `target = <path>` and raising a Python SyntaxError. That error
    // was swallowed by `except Exception: pass` and `2>/dev/null`, so the rate
    // data file was never written and CCRW always saw Claude as stale/offline.
    //
    // The target path and the statusline payload are passed through the
    // `CCRW_RATE_DATA_PATH` and `CCRW_STATUSLINE_INPUT` environment variables
    // (the path is shell-quoted via `shell_quote`) instead of being inlined
    // into the program text, so any characters in the path/payload are handled
    // safely and the Python source stays free of shell interpolation.
    format!(
        r#"#!/bin/bash
# CCRW StatusLine Helper — auto-generated by claude-code-rate-watcher
{helper_marker}
# Reads Claude Code statusline JSON from stdin, extracts rate_limits,
# and writes them to {data_path} for CCRW to consume.

input=$(cat)
export CCRW_RATE_DATA_PATH={data_path_quoted}
export CCRW_STATUSLINE_INPUT="$input"
python3 <<'CCRW_PY' 2>/dev/null
import os, sys, json, time, tempfile
try:
    data = json.loads(os.environ.get('CCRW_STATUSLINE_INPUT', ''))
    out = {{}}
    rl = data.get('rate_limits') or {{}}
    fh = rl.get('five_hour')
    if fh:
        out['five_hour_percent'] = int(fh.get('used_percentage', 0))
        ra = fh.get('resets_at')
        if ra is not None:
            out['five_hour_resets_at'] = str(ra)
    sd = rl.get('seven_day')
    if sd:
        out['seven_day_percent'] = int(sd.get('used_percentage', 0))
        ra = sd.get('resets_at')
        if ra is not None:
            out['seven_day_resets_at'] = str(ra)
    out['is_live'] = True
    out['timestamp'] = int(time.time())
    target = os.environ['CCRW_RATE_DATA_PATH']
    directory = os.path.dirname(target)
    os.makedirs(directory, exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix='.ccrw-rate-data.', suffix='.tmp', dir=directory)
    try:
        with os.fdopen(fd, 'w') as f:
            json.dump(out, f)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, target)
        try:
            dir_fd = os.open(directory, os.O_DIRECTORY)
            try:
                os.fsync(dir_fd)
            finally:
                os.close(dir_fd)
        except Exception:
            pass
    except Exception:
        try:
            os.unlink(tmp)
        except Exception:
            pass
        raise
except Exception:
    pass
CCRW_PY
if [ -n "${{CCRW_ORIGINAL_STATUSLINE:-}}" ]; then
    printf "%s" "$input" | bash -lc "$CCRW_ORIGINAL_STATUSLINE"
fi
"#,
        helper_marker = HELPER_SCRIPT_MARKER,
        data_path = data_path.display(),
        data_path_quoted = shell_quote(&data_path.to_string_lossy())
    )
}

/// Check if the statusline integration is currently installed.
pub fn is_installed() -> bool {
    let settings_path = match dirs::home_dir() {
        Some(h) => h.join(".claude").join("settings.json"),
        None => return false,
    };
    let script_path = match helper_script_path() {
        Some(p) => p,
        None => return false,
    };

    if !script_path.exists() {
        return false;
    }
    if !helper_script_is_current(&script_path) {
        return false;
    }

    // Check if settings.json points to our script
    if let Ok(content) = std::fs::read_to_string(&settings_path)
        && let Ok(settings) = serde_json::from_str::<serde_json::Value>(&content)
        && let Some(cmd) = settings
            .get("statusLine")
            .and_then(|v| v.get("command"))
            .and_then(|v| v.as_str())
    {
        return cmd.contains(HELPER_SCRIPT_FILENAME);
    }

    false
}

fn helper_script_is_current(script_path: &Path) -> bool {
    std::fs::read_to_string(script_path)
        .map(|content| content.contains(HELPER_SCRIPT_MARKER))
        .unwrap_or(false)
}

/// Configure the statusLine entry in ~/.claude/settings.json.
fn configure_settings(script_path: &Path) -> Result<(), String> {
    let settings_path = dirs::home_dir()
        .ok_or("Cannot find home directory")?
        .join(".claude")
        .join("settings.json");
    if let Some(parent) = settings_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create Claude settings directory: {}", e))?;
    }

    let settings: serde_json::Value = if settings_path.exists() {
        let content = std::fs::read_to_string(&settings_path)
            .map_err(|e| format!("Failed to read settings.json: {}", e))?;
        serde_json::from_str(&content)
            .map_err(|e| format!("Failed to parse settings.json: {}", e))?
    } else {
        serde_json::json!({})
    };

    let settings = configured_settings(settings, script_path);
    let output = serde_json::to_string_pretty(&settings)
        .map_err(|e| format!("Failed to serialize settings: {}", e))?;
    backup_existing(&settings_path)?;
    write_atomic(&settings_path, output.as_bytes(), None)?;

    Ok(())
}

fn backup_existing(path: &Path) -> Result<(), String> {
    if path.exists() {
        let backup = path.with_extension("json.ccrw.bak");
        std::fs::copy(path, backup)
            .map_err(|e| format!("Failed to backup settings.json: {}", e))?;
    }
    Ok(())
}

fn write_atomic(path: &Path, content: &[u8], mode: Option<u32>) -> Result<(), String> {
    let parent = path.parent().ok_or("Cannot find parent directory")?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("Failed to create parent directory: {}", e))?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".ccrw.")
        .tempfile_in(parent)
        .map_err(|e| format!("Failed to create temp file: {}", e))?;
    tmp.write_all(content)
        .map_err(|e| format!("Failed to write temp file: {}", e))?;
    tmp.as_file_mut()
        .sync_all()
        .map_err(|e| format!("Failed to sync temp file: {}", e))?;

    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(mode))
            .map_err(|e| format!("Failed to set temp file permissions: {}", e))?;
    }

    tmp.persist(path)
        .map_err(|e| format!("Failed to replace {}: {}", path.display(), e.error))?;
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn configured_settings(mut settings: serde_json::Value, script_path: &Path) -> serde_json::Value {
    let existing_command = settings
        .get("statusLine")
        .and_then(|v| v.get("command"))
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let original_command = settings
        .get("_ccrw_original_statusline")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| {
            existing_command
                .as_deref()
                .and_then(extract_original_statusline)
                .map(str::to_string)
        })
        .or_else(|| {
            existing_command
                .as_deref()
                .filter(|cmd| !cmd.contains(HELPER_SCRIPT_FILENAME))
                .map(str::to_string)
        });

    let command = if let Some(original) = &original_command {
        settings["_ccrw_original_statusline"] = serde_json::Value::String(original.clone());
        format!(
            "CCRW_ORIGINAL_STATUSLINE={} {}",
            shell_quote(original),
            shell_quote(&script_path.to_string_lossy())
        )
    } else {
        shell_quote(&script_path.to_string_lossy())
    };

    settings["statusLine"] = serde_json::json!({
        "type": "command",
        "command": command
    });

    settings
}

fn extract_original_statusline(command: &str) -> Option<&str> {
    if !command.contains(HELPER_SCRIPT_FILENAME) {
        return None;
    }
    let prefix = "CCRW_ORIGINAL_STATUSLINE='";
    let start = command.find(prefix)? + prefix.len();
    let rest = &command[start..];
    let end = rest.find("' ")?;
    Some(&rest[..end])
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_settings_preserves_existing_statusline_command() {
        let script = PathBuf::from("/Users/nico/.claude/ccrw-statusline.sh");
        let settings = serde_json::json!({
            "statusLine": {
                "type": "command",
                "command": "node custom-statusline.js"
            }
        });

        let configured = configured_settings(settings, &script);
        assert_eq!(
            configured["_ccrw_original_statusline"].as_str(),
            Some("node custom-statusline.js")
        );
        let command = configured["statusLine"]["command"].as_str().unwrap();
        assert!(command.contains("CCRW_ORIGINAL_STATUSLINE='node custom-statusline.js'"));
        assert!(command.contains("/Users/nico/.claude/ccrw-statusline.sh"));
    }

    #[test]
    fn configured_settings_is_idempotent_for_ccrw_command() {
        let script = PathBuf::from("/Users/nico/.claude/ccrw-statusline.sh");
        let once = configured_settings(
            serde_json::json!({
                "statusLine": {
                    "type": "command",
                    "command": "node custom-statusline.js"
                }
            }),
            &script,
        );
        let twice = configured_settings(once.clone(), &script);

        assert_eq!(once, twice);
    }

    #[test]
    fn configured_settings_prefers_saved_original_command_on_reinstall() {
        let script = PathBuf::from("/Users/nico/.claude/ccrw-statusline.sh");
        let settings = serde_json::json!({
            "_ccrw_original_statusline": "printf '%s' \"$input\"",
            "statusLine": {
                "type": "command",
                "command": "CCRW_ORIGINAL_STATUSLINE='printf '\\''%s'\\'' \"$input\"' '/Users/nico/.claude/ccrw-statusline.sh'"
            }
        });

        let configured = configured_settings(settings, &script);

        assert_eq!(
            configured["_ccrw_original_statusline"].as_str(),
            Some("printf '%s' \"$input\"")
        );
    }

    #[test]
    fn configured_settings_does_not_create_original_when_none_exists() {
        let script = PathBuf::from("/Users/nico/.claude/ccrw-statusline.sh");
        let configured = configured_settings(serde_json::json!({}), &script);

        assert!(configured.get("_ccrw_original_statusline").is_none());
        assert_eq!(
            configured["statusLine"]["command"].as_str(),
            Some("'/Users/nico/.claude/ccrw-statusline.sh'")
        );
    }

    #[test]
    fn helper_script_current_requires_version_marker() {
        let path = std::env::temp_dir().join(format!(
            "ccrw-statusline-helper-current-{}.sh",
            std::process::id()
        ));
        std::fs::write(&path, "#!/bin/bash\n").unwrap();
        assert!(!helper_script_is_current(&path));

        std::fs::write(&path, format!("#!/bin/bash\n{HELPER_SCRIPT_MARKER}\n")).unwrap();
        assert!(helper_script_is_current(&path));

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn helper_script_records_heartbeat_even_without_rate_limits() {
        let data_path = PathBuf::from("/tmp/ccrw-rate-data.json");

        let script = helper_script_content(&data_path);

        assert!(script.contains(HELPER_SCRIPT_MARKER));
        assert!(script.contains("rl = data.get('rate_limits') or {}"));
        assert!(script.contains("out['timestamp'] = int(time.time())"));
        assert!(!script.contains("if not rl:"));
    }

    /// Regression test for the bug where the embedded Python program was wrapped
    /// in `python3 -c "..."`, letting the shell strip the inner double quotes
    /// around `target = "<path>"` and raising a SyntaxError that was silently
    /// swallowed. The generated helper must actually run end-to-end and write a
    /// valid rate-data file when fed a realistic statusline payload.
    #[test]
    fn generated_helper_actually_writes_rate_data_when_executed() {
        // Skip cleanly if python3 / bash aren't available on this runner.
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            eprintln!("python3 not available; skipping integration test");
            return;
        }

        let dir = std::env::temp_dir().join(format!(
            "ccrw-helper-exec-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let data_path = dir.join("ccrw-rate-data.json");
        let script_path = dir.join("ccrw-statusline.sh");

        let script = helper_script_content(&data_path);
        std::fs::write(&script_path, &script).unwrap();

        let payload = r#"{"rate_limits":{"five_hour":{"used_percentage":88,"resets_at":1777980000},"seven_day":{"used_percentage":44,"resets_at":1778565600}}}"#;

        let mut child = std::process::Command::new("bash")
            .arg(&script_path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("failed to spawn helper");
        {
            use std::io::Write as _;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(payload.as_bytes())
                .unwrap();
        }
        let status = child.wait().expect("helper did not exit");
        assert!(status.success(), "helper exited non-zero");

        let written = std::fs::read_to_string(&data_path)
            .expect("helper did not write rate-data file (regression!)");
        let parsed: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(parsed["five_hour_percent"], 88);
        assert_eq!(parsed["seven_day_percent"], 44);
        assert_eq!(parsed["is_live"], true);
        assert!(parsed["timestamp"].as_u64().unwrap() > 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
