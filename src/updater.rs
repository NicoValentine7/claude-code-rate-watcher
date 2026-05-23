use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use serde::Deserialize;

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const GITHUB_OWNER: &str = "NicoValentine7";
const GITHUB_REPO: &str = "claude-code-rate-watcher";
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 3600); // 6 hours
const ASSET_NAME: &str = "claude-code-rate-watcher-macos-universal.tar.gz";

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub version: String,
    pub download_url: String,
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

pub struct Updater {
    state: Arc<Mutex<UpdaterState>>,
}

struct UpdaterState {
    last_check: Option<Instant>,
    available: Option<UpdateInfo>,
}

impl Updater {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(UpdaterState {
                last_check: None,
                available: None,
            })),
        }
    }

    /// Check for updates (rate-limited to CHECK_INTERVAL).
    pub fn check(&self) -> Option<UpdateInfo> {
        let mut state = self.state.lock().unwrap();
        if let Some(last) = state.last_check {
            if last.elapsed() < CHECK_INTERVAL {
                return state.available.clone();
            }
        }
        state.last_check = Some(Instant::now());

        match check_github_release() {
            Ok(info) => {
                state.available = info.clone();
                info
            }
            Err(_) => state.available.clone(),
        }
    }

    pub fn get_available(&self) -> Option<UpdateInfo> {
        self.state.lock().unwrap().available.clone()
    }

    /// Download, extract, replace binary, and restart.
    pub fn apply_update(info: &UpdateInfo) -> Result<(), String> {
        let binary = current_binary_path()?;
        let _update_lock = UpdateLock::acquire()?;
        let tarball = download_tarball(&info.download_url)?;
        let new_binary = extract_binary(&tarball)?;
        verify_binary_version(&new_binary, &info.version)?;

        let original_permissions = fs::metadata(&binary)
            .map_err(|e| format!("metadata failed: {}", e))?
            .permissions();
        let backup = binary.with_extension("bak");
        let _ = fs::remove_file(&backup);
        fs::rename(&binary, &backup).map_err(|e| format!("backup failed: {}", e))?;

        match fs::rename(&new_binary, &binary) {
            Ok(_) => {
                let mut perms = original_permissions;
                perms.set_mode(perms.mode() | 0o755);
                if let Err(e) = fs::set_permissions(&binary, perms) {
                    let _ = fs::rename(&backup, &binary);
                    return Err(format!("permission update failed: {}", e));
                }
                if let Err(e) = verify_binary_version(&binary, &info.version) {
                    let _ = fs::rename(&binary, &new_binary);
                    let _ = fs::rename(&backup, &binary);
                    return Err(format!("installed binary verification failed: {}", e));
                }
                let _ = fs::remove_file(&backup);
            }
            Err(e) => {
                let _ = fs::rename(&backup, &binary);
                return Err(format!("replace failed: {}", e));
            }
        }

        // Restart: exec the new binary
        restart(&binary);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    Homebrew,
    AppBundle,
    LooseBinary,
    Unknown,
}

fn check_github_release() -> Result<Option<UpdateInfo>, String> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/releases/latest",
        GITHUB_OWNER, GITHUB_REPO
    );

    let response: GitHubRelease = ureq::get(&url)
        .header("User-Agent", "claude-code-rate-watcher")
        .header("Accept", "application/vnd.github.v3+json")
        .call()
        .map_err(|e| e.to_string())?
        .body_mut()
        .read_json()
        .map_err(|e| e.to_string())?;

    let remote_tag = response.tag_name.trim_start_matches('v');
    let remote_ver = semver::Version::parse(remote_tag).map_err(|e| e.to_string())?;
    let current_ver = semver::Version::parse(CURRENT_VERSION).map_err(|e| e.to_string())?;

    if remote_ver > current_ver {
        if let Some(asset) = response.assets.iter().find(|a| a.name == ASSET_NAME) {
            return Ok(Some(UpdateInfo {
                version: remote_tag.to_string(),
                download_url: asset.browser_download_url.clone(),
            }));
        }
    }

    Ok(None)
}

/// Detect if running from a Homebrew Cellar install.
pub fn is_homebrew_install() -> bool {
    current_install_kind() == InstallKind::Homebrew
}

pub fn current_install_kind() -> InstallKind {
    std::env::current_exe()
        .ok()
        .map(|path| install_kind_for_path(&path))
        .unwrap_or(InstallKind::Unknown)
}

pub fn install_kind_for_path(path: &Path) -> InstallKind {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if find_parent_app_bundle(&canonical).is_some() {
        return InstallKind::AppBundle;
    }
    if is_homebrew_path(&canonical) {
        return InstallKind::Homebrew;
    }
    if canonical.file_name().is_some_and(|name| name == "ccrw") {
        return InstallKind::LooseBinary;
    }
    InstallKind::Unknown
}

fn is_homebrew_path(path: &Path) -> bool {
    let parts = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(value) => value.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>();

    parts
        .windows(2)
        .any(|window| window == ["Homebrew", "Cellar"])
        || parts
            .windows(2)
            .any(|window| window == ["homebrew", "Cellar"])
        || parts
            .windows(2)
            .any(|window| window == ["Cellar", "claude-code-rate-watcher"])
}

fn current_binary_path() -> Result<PathBuf, String> {
    let binary = std::env::current_exe().map_err(|e| format!("cannot find current exe: {}", e))?;
    match install_kind_for_path(&binary) {
        InstallKind::Homebrew => Err(
            "Auto-update disabled for Homebrew installs. Use `brew upgrade NicoValentine7/tap/claude-code-rate-watcher`."
                .to_string(),
        ),
        InstallKind::AppBundle => Err(
            "Auto-update disabled for app bundle installs because releases currently ship a standalone binary. Download the latest release or use Homebrew."
                .to_string(),
        ),
        InstallKind::Unknown => Err(
            "Auto-update disabled for unknown install location. Download the latest release or use Homebrew."
                .to_string(),
        ),
        InstallKind::LooseBinary => Ok(binary),
    }
}

fn download_tarball(url: &str) -> Result<Vec<u8>, String> {
    let response = ureq::get(url)
        .header("User-Agent", "claude-code-rate-watcher")
        .call()
        .map_err(|e| format!("download failed: {}", e))?;
    let mut buf = Vec::new();
    response
        .into_body()
        .as_reader()
        .read_to_end(&mut buf)
        .map_err(|e| format!("read failed: {}", e))?;
    Ok(buf)
}

fn extract_binary(tarball: &[u8]) -> Result<PathBuf, String> {
    let decoder = GzDecoder::new(tarball);
    let mut archive = tar::Archive::new(decoder);
    let tmp_dir = std::env::temp_dir().join(format!("crw-update-{}", std::process::id()));
    fs::create_dir_all(&tmp_dir).map_err(|e| e.to_string())?;

    let mut extracted = None;
    for entry in archive
        .entries()
        .map_err(|e| format!("read tarball failed: {}", e))?
    {
        let mut entry = entry.map_err(|e| format!("read tar entry failed: {}", e))?;
        let path = entry
            .path()
            .map_err(|e| format!("read tar path failed: {}", e))?;
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or("invalid file name in tarball")?;

        if name != "ccrw" && name != "claude-code-rate-watcher" {
            continue;
        }
        if path.components().count() != 1 {
            return Err("release tarball must contain the binary at top level".to_string());
        }
        if extracted.is_some() {
            return Err("release tarball contains multiple candidate binaries".to_string());
        }
        let output = tmp_dir.join("ccrw");
        entry
            .unpack(&output)
            .map_err(|e| format!("extract failed: {}", e))?;
        fs::set_permissions(&output, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("set extracted permissions failed: {}", e))?;
        extracted = Some(output);
    }

    extracted.ok_or_else(|| "binary not found in tarball".to_string())
}

fn verify_binary_version(binary: &Path, version: &str) -> Result<(), String> {
    let output = Command::new(binary)
        .arg("--version")
        .output()
        .map_err(|e| format!("failed to run extracted binary: {}", e))?;
    if !output.status.success() {
        return Err(format!("binary --version exited with {}", output.status));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let expected = format!("ccrw {}", version);
    if stdout != expected {
        return Err(format!("expected '{}', got '{}'", expected, stdout));
    }
    Ok(())
}

struct UpdateLock {
    _file: File,
}

impl UpdateLock {
    fn acquire() -> Result<Self, String> {
        let path = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("ccrw")
            .join("update.lock");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create update lock dir failed: {}", e))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| format!("open update lock failed: {}", e))?;
        let rc = unsafe {
            libc::flock(
                std::os::fd::AsRawFd::as_raw_fd(&file),
                libc::LOCK_EX | libc::LOCK_NB,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock {
                return Err("another update is already in progress".to_string());
            }
            return Err(format!("lock update failed: {}", err));
        }
        Ok(Self { _file: file })
    }
}

fn restart(binary: &PathBuf) -> ! {
    restart_app(binary);
}

pub fn restart_app(binary: &PathBuf) -> ! {
    // If running from .app bundle, use `open` to relaunch so macOS sets up
    // the proper NSApplication context (required for menu bar tray icon).
    if let Some(app_path) = find_parent_app_bundle(binary) {
        let _ = std::process::Command::new("open")
            .args(["-a", &app_path.to_string_lossy()])
            .spawn();
        std::process::exit(0);
    }

    // Spawn new process via shell with a short delay so this process can
    // fully exit and release the macOS WindowServer / tray icon resources
    // before the new instance starts up.
    // Use setsid() to create a new session, fully detaching the child
    // from this process's session so macOS won't kill it on parent exit.
    let bin_str = binary.to_string_lossy().to_string();
    unsafe {
        let _ = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("sleep 2 && exec \"{}\"", bin_str)])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .pre_exec(|| {
                libc::setsid();
                Ok(())
            })
            .spawn();
    }
    std::process::exit(0);
}

/// Walk up the path to find a `.app` bundle parent directory.
fn find_parent_app_bundle(binary: &PathBuf) -> Option<PathBuf> {
    let mut path = binary.as_path();
    while let Some(parent) = path.parent() {
        if parent.extension().is_some_and(|ext| ext == "app") {
            return Some(parent.to_path_buf());
        }
        path = parent;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_kind_detects_homebrew_cellar_paths() {
        assert_eq!(
            install_kind_for_path(Path::new(
                "/opt/homebrew/Cellar/claude-code-rate-watcher/0.13.3/bin/ccrw"
            )),
            InstallKind::Homebrew
        );
        assert_eq!(
            install_kind_for_path(Path::new(
                "/usr/local/Cellar/claude-code-rate-watcher/0.13.3/bin/ccrw"
            )),
            InstallKind::Homebrew
        );
    }

    #[test]
    fn install_kind_detects_app_bundle_paths() {
        assert_eq!(
            install_kind_for_path(Path::new(
                "/Applications/Claude Code Rate Watcher.app/Contents/MacOS/ccrw"
            )),
            InstallKind::AppBundle
        );
    }

    #[test]
    fn install_kind_detects_loose_binary_paths() {
        assert_eq!(
            install_kind_for_path(Path::new("/Users/nico/projects/ccrw/target/release/ccrw")),
            InstallKind::LooseBinary
        );
    }
}
