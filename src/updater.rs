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
const RELEASE_METADATA_MAX_BYTES: u64 = 512 * 1024;
const TARBALL_MAX_BYTES: u64 = 64 * 1024 * 1024;
const EXTRACTED_BINARY_MAX_BYTES: u64 = 128 * 1024 * 1024;
const VERSION_SMOKE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, serde::Serialize)]
pub struct UpdateInfo {
    pub version: String,
    pub download_url: String,
    pub install_kind: InstallKind,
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
        verify_binary_metadata(&new_binary.path)?;
        verify_binary_version(&new_binary.path, &info.version)?;

        let original_permissions = fs::metadata(&binary)
            .map_err(|e| format!("metadata failed: {}", e))?
            .permissions();
        let backup = binary.with_extension("bak");
        let _ = fs::remove_file(&backup);
        fs::rename(&binary, &backup).map_err(|e| format!("backup failed: {}", e))?;

        match fs::rename(&new_binary.path, &binary) {
            Ok(_) => {
                let mut perms = original_permissions;
                perms.set_mode(perms.mode() | 0o755);
                if let Err(e) = fs::set_permissions(&binary, perms) {
                    let _ = fs::rename(&backup, &binary);
                    return Err(format!("permission update failed: {}", e));
                }
                if let Err(e) = verify_binary_version(&binary, &info.version) {
                    let _ = fs::rename(&binary, &new_binary.path);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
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

    let response = updater_agent()
        .get(&url)
        .header("User-Agent", "claude-code-rate-watcher")
        .header("Accept", "application/vnd.github.v3+json")
        .call()
        .map_err(|e| e.to_string())?;
    let body = read_limited(
        response.into_body().as_reader(),
        RELEASE_METADATA_MAX_BYTES,
        "release metadata",
    )?;
    let response: GitHubRelease = serde_json::from_slice(&body).map_err(|e| e.to_string())?;

    let remote_tag = response.tag_name.trim_start_matches('v');
    let remote_ver = semver::Version::parse(remote_tag).map_err(|e| e.to_string())?;
    let current_ver = semver::Version::parse(CURRENT_VERSION).map_err(|e| e.to_string())?;

    if remote_ver > current_ver {
        if let Some(asset) = response.assets.iter().find(|a| a.name == ASSET_NAME) {
            return Ok(Some(UpdateInfo {
                version: remote_tag.to_string(),
                download_url: asset.browser_download_url.clone(),
                install_kind: current_install_kind(),
            }));
        }
    }

    Ok(None)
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
    let response = updater_agent()
        .get(url)
        .header("User-Agent", "claude-code-rate-watcher")
        .call()
        .map_err(|e| format!("download failed: {}", e))?;
    read_limited(
        response.into_body().as_reader(),
        TARBALL_MAX_BYTES,
        "release asset",
    )
}

struct StagedBinary {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn extract_binary(tarball: &[u8]) -> Result<StagedBinary, String> {
    let decoder = GzDecoder::new(tarball);
    let mut archive = tar::Archive::new(decoder);
    let tmp_dir = tempfile::Builder::new()
        .prefix("ccrw-update-")
        .tempdir()
        .map_err(|e| format!("create staging dir failed: {}", e))?;
    fs::set_permissions(tmp_dir.path(), fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("secure staging dir failed: {}", e))?;

    let mut extracted = None;
    for entry in archive
        .entries()
        .map_err(|e| format!("read tarball failed: {}", e))?
    {
        let mut entry = entry.map_err(|e| format!("read tar entry failed: {}", e))?;
        let path = entry
            .path()
            .map_err(|e| format!("read tar path failed: {}", e))?
            .into_owned();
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
        if !path
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
        {
            return Err("release tarball contains an unsafe binary path".to_string());
        }
        if !entry.header().entry_type().is_file() {
            return Err("release tarball candidate must be a regular file".to_string());
        }
        let size = entry
            .header()
            .size()
            .map_err(|e| format!("read tar entry size failed: {}", e))?;
        if size == 0 || size > EXTRACTED_BINARY_MAX_BYTES {
            return Err(format!("release binary size is invalid: {} bytes", size));
        }
        if extracted.is_some() {
            return Err("release tarball contains multiple candidate binaries".to_string());
        }
        let output = tmp_dir.path().join("ccrw");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&output)
            .map_err(|e| format!("create staged binary failed: {}", e))?;
        std::io::copy(&mut entry, &mut file).map_err(|e| format!("extract failed: {}", e))?;
        file.sync_all()
            .map_err(|e| format!("sync staged binary failed: {}", e))?;
        fs::set_permissions(&output, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("set extracted permissions failed: {}", e))?;
        extracted = Some(output);
    }

    extracted
        .map(|path| StagedBinary {
            _dir: tmp_dir,
            path,
        })
        .ok_or_else(|| "binary not found in tarball".to_string())
}

fn verify_binary_version(binary: &Path, version: &str) -> Result<(), String> {
    let mut child = Command::new(binary)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run binary smoke test: {}", e))?;
    let started = Instant::now();
    let output = loop {
        if child
            .try_wait()
            .map_err(|e| format!("failed to poll binary smoke test: {}", e))?
            .is_some()
        {
            break child
                .wait_with_output()
                .map_err(|e| format!("failed to read binary smoke test output: {}", e))?;
        }
        if started.elapsed() > VERSION_SMOKE_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return Err("binary --version timed out".to_string());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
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

fn verify_binary_metadata(binary: &Path) -> Result<(), String> {
    let metadata = fs::metadata(binary).map_err(|e| format!("staged binary metadata: {}", e))?;
    if !metadata.is_file() {
        return Err("staged binary is not a regular file".to_string());
    }
    let len = metadata.len();
    if len == 0 || len > EXTRACTED_BINARY_MAX_BYTES {
        return Err(format!("staged binary size is invalid: {} bytes", len));
    }

    let mut file = File::open(binary).map_err(|e| format!("open staged binary failed: {}", e))?;
    let mut magic = [0_u8; 4];
    file.read_exact(&mut magic)
        .map_err(|e| format!("read staged binary magic failed: {}", e))?;
    if !is_mach_o_magic(magic) {
        return Err("staged binary is not a Mach-O executable".to_string());
    }

    Ok(())
}

fn is_mach_o_magic(magic: [u8; 4]) -> bool {
    matches!(
        magic,
        [0xfe, 0xed, 0xfa, 0xce]
            | [0xce, 0xfa, 0xed, 0xfe]
            | [0xfe, 0xed, 0xfa, 0xcf]
            | [0xcf, 0xfa, 0xed, 0xfe]
            | [0xca, 0xfe, 0xba, 0xbe]
            | [0xbe, 0xba, 0xfe, 0xca]
            | [0xca, 0xfe, 0xba, 0xbf]
            | [0xbf, 0xba, 0xfe, 0xca]
    )
}

fn updater_agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .build(),
    )
}

fn read_limited<R: Read>(reader: R, max_bytes: u64, label: &str) -> Result<Vec<u8>, String> {
    let mut limited = reader.take(max_bytes + 1);
    let mut buf = Vec::new();
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {} failed: {}", label, e))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!("{} exceeds {} bytes", label, max_bytes));
    }
    Ok(buf)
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
    // The binary path is passed as an argument, not interpolated into shell code.
    // Use setsid() to create a new session, fully detaching the child
    // from this process's session so macOS won't kill it on parent exit.
    let bin_str = binary.to_string_lossy().to_string();
    unsafe {
        let _ = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 2; exec \"$1\"", "ccrw-restart", &bin_str])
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

pub fn brew_binary() -> PathBuf {
    ["/opt/homebrew/bin/brew", "/usr/local/bin/brew"]
        .iter()
        .map(PathBuf::from)
        .find(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from("brew"))
}

pub fn homebrew_relaunch_binary() -> Result<PathBuf, String> {
    let output = Command::new(brew_binary())
        .arg("--prefix")
        .output()
        .map_err(|e| format!("brew --prefix failed: {}", e))?;
    if !output.status.success() {
        return Err(format!("brew --prefix exited with {}", output.status));
    }

    let prefix = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stable_bin = PathBuf::from(prefix).join("bin").join("ccrw");
    if stable_bin.exists() {
        return Ok(stable_bin);
    }

    ["/opt/homebrew/bin/ccrw", "/usr/local/bin/ccrw"]
        .iter()
        .map(PathBuf::from)
        .find(|path| path.exists())
        .ok_or_else(|| "could not find stable Homebrew ccrw binary".to_string())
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

    #[test]
    fn mach_o_magic_accepts_common_macos_executable_headers() {
        assert!(is_mach_o_magic([0xca, 0xfe, 0xba, 0xbe]));
        assert!(is_mach_o_magic([0xfe, 0xed, 0xfa, 0xcf]));
        assert!(!is_mach_o_magic(*b"nope"));
    }

    #[test]
    fn read_limited_rejects_oversized_body() {
        let err = read_limited(std::io::Cursor::new(vec![1_u8; 4]), 3, "test body")
            .expect_err("oversized bodies must fail");

        assert!(err.contains("test body exceeds 3 bytes"));
    }
}
