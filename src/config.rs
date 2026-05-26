use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

fn enabled() -> bool {
    true
}

/// Which individual rate-limit windows are shown in the menu bar and popover.
/// Each window can be toggled independently from the Display settings menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleWindows {
    #[serde(default = "enabled")]
    pub claude_5h: bool,
    #[serde(default = "enabled")]
    pub claude_week: bool,
    #[serde(default = "enabled")]
    pub codex_5h: bool,
    #[serde(default = "enabled")]
    pub codex_week: bool,
}

impl Default for VisibleWindows {
    fn default() -> Self {
        Self {
            claude_5h: true,
            claude_week: true,
            codex_5h: true,
            codex_week: true,
        }
    }
}

impl VisibleWindows {
    /// Returns a new value with the given window toggled, or `None` for an unknown key.
    pub fn toggled(self, key: &str) -> Option<Self> {
        let mut next = self;
        match key {
            "claude_5h" => next.claude_5h = !next.claude_5h,
            "claude_week" => next.claude_week = !next.claude_week,
            "codex_5h" => next.codex_5h = !next.codex_5h,
            "codex_week" => next.codex_week = !next.codex_week,
            _ => return None,
        }
        Some(next)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub visible: VisibleWindows,
    #[serde(default)]
    pub api_direct_read_enabled: bool,
}

fn config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("claude-code-rate-watcher").join("config.json"))
}

pub fn load() -> Config {
    let Some(path) = config_path() else {
        return Config::default();
    };
    let Ok(content) = std::fs::read_to_string(&path) else {
        return Config::default();
    };
    serde_json::from_str(&content).unwrap_or_default()
}

pub fn save(config: &Config) {
    let Some(path) = config_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(config) {
        let _ = write_atomic(&path, json.as_bytes());
    }
}

fn write_atomic(path: &Path, content: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("Cannot find config parent")?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".ccrw-config.")
        .tempfile_in(parent)
        .map_err(|e| format!("Failed to create config temp file: {}", e))?;
    tmp.write_all(content)
        .map_err(|e| format!("Failed to write config temp file: {}", e))?;
    tmp.as_file_mut()
        .sync_all()
        .map_err(|e| format!("Failed to sync config temp file: {}", e))?;
    tmp.persist(path)
        .map_err(|e| format!("Failed to replace config file: {}", e.error))?;
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_shows_every_window() {
        let v = VisibleWindows::default();
        assert!(v.claude_5h && v.claude_week && v.codex_5h && v.codex_week);
        assert_eq!(Config::default().visible, VisibleWindows::default());
    }

    #[test]
    fn toggled_flips_only_the_named_window() {
        let v = VisibleWindows::default();

        let off = v.toggled("codex_week").unwrap();
        assert!(!off.codex_week);
        assert!(off.claude_5h && off.claude_week && off.codex_5h);

        let back = off.toggled("codex_week").unwrap();
        assert_eq!(back, v);
    }

    #[test]
    fn toggled_rejects_unknown_key() {
        assert_eq!(VisibleWindows::default().toggled("nope"), None);
    }

    #[test]
    fn config_deserializes_with_missing_fields() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.visible, VisibleWindows::default());
        assert!(!config.api_direct_read_enabled);

        let partial: Config = serde_json::from_str(r#"{"visible":{"codex_5h":false}}"#).unwrap();
        assert!(!partial.visible.codex_5h);
        assert!(partial.visible.claude_5h);
    }

    #[test]
    fn api_direct_read_can_be_enabled_from_config() {
        let config: Config = serde_json::from_str(r#"{"api_direct_read_enabled":true}"#).unwrap();

        assert!(config.api_direct_read_enabled);
        assert_eq!(config.visible, VisibleWindows::default());
    }
}
