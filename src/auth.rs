use std::process::Command;
use std::time::Duration;

use crate::diagnostics;

const OAUTH_TOKEN_URL: &str = "https://console.anthropic.com/v1/oauth/token";
const OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CLAUDE_CODE_KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
const CLAUDE_CODE_KEYCHAIN_ACCOUNT: &str = "Claude Code-credentials";

/// Authentication credentials for Anthropic API.
#[derive(Clone)]
pub enum AuthCredential {
    /// Cookie-based auth (from cookie.claude keychain entry)
    Cookie(String),
    /// Bearer token auth (from Claude Code-credentials keychain entry)
    Bearer(String),
}

impl AuthCredential {
    pub fn kind(&self) -> &'static str {
        match self {
            AuthCredential::Cookie(_) => "cookie",
            AuthCredential::Bearer(_) => "bearer",
        }
    }
}

pub trait CredentialProvider: Send + Sync {
    fn get_credential(&self) -> Option<AuthCredential>;
    fn is_token_expired(&self) -> bool;
    fn refresh_token(&self) -> Result<String, String>;
    fn refresh_session_status(&self) -> bool;
}

pub struct KeychainCredentialProvider;

impl CredentialProvider for KeychainCredentialProvider {
    fn get_credential(&self) -> Option<AuthCredential> {
        get_credential()
    }

    fn is_token_expired(&self) -> bool {
        is_token_expired()
    }

    fn refresh_token(&self) -> Result<String, String> {
        refresh_token()
    }

    fn refresh_session_status(&self) -> bool {
        run_claude_auth_status()
    }
}

/// Try to obtain authentication credentials from macOS Keychain.
/// Priority: 1) Claude Code-credentials (Bearer), 2) cookie.claude (Cookie)
pub fn get_credential() -> Option<AuthCredential> {
    // Try Bearer token first (from `claude setup-token` or normal OAuth flow)
    if let Some(token) = get_bearer_token() {
        diagnostics::event("auth.credential found kind=bearer");
        return Some(AuthCredential::Bearer(token));
    }

    // Fallback: cookie-based auth from Claude Desktop
    if let Some(cookie) = get_cookie_header() {
        diagnostics::event("auth.credential found kind=cookie");
        return Some(AuthCredential::Cookie(cookie));
    }

    diagnostics::event("auth.credential missing");
    None
}

/// Check if the stored access token is expired (or about to expire in 5 minutes).
pub fn is_token_expired() -> bool {
    let raw = match read_keychain_entry() {
        Some(r) => r,
        None => {
            diagnostics::event("auth.token_expiry missing_keychain_entry");
            return true;
        }
    };
    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            diagnostics::event(format!("auth.token_expiry parse_error err={}", e));
            return true;
        }
    };
    let expires_at = parsed
        .get("claudeAiOauth")
        .and_then(|o| o.get("expiresAt"))
        .and_then(|v| v.as_i64());

    match expires_at {
        Some(ms) => {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            // Expired or expires within 5 minutes
            let expired = ms < now_ms + 300_000;
            diagnostics::event(format!(
                "auth.token_expiry checked expired={} millis_until_expiry={}",
                expired,
                ms.saturating_sub(now_ms)
            ));
            expired
        }
        None => {
            diagnostics::event("auth.token_expiry missing_expires_at");
            true
        }
    }
}

/// Refresh the OAuth token using the stored refresh token.
/// Returns Ok(new_access_token) on success, Err(message) on failure.
pub fn refresh_token() -> Result<String, String> {
    diagnostics::event("auth.refresh_token start");
    let raw = read_keychain_entry().ok_or("No keychain entry found")?;
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("Parse error: {}", e))?;

    let oauth = parsed
        .get("claudeAiOauth")
        .ok_or("No claudeAiOauth field")?;
    let refresh_tok = oauth
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .ok_or("No refreshToken found")?;

    eprintln!("[auth] Refreshing OAuth token...");

    let agent = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .build(),
    );

    let mut response = agent
        .post(OAUTH_TOKEN_URL)
        .header("Content-Type", "application/json")
        .send_json(serde_json::json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh_tok,
            "client_id": OAUTH_CLIENT_ID,
        }))
        .map_err(|e| format!("Refresh request failed: {}", e))?;

    let body: serde_json::Value = response
        .body_mut()
        .read_json()
        .map_err(|e| format!("Parse refresh response: {}", e))?;

    let new_access = body
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or("No access_token in response")?
        .to_string();
    let new_refresh = body
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let new_expires_in = body.get("expires_in").and_then(|v| v.as_i64());

    // Build updated keychain entry
    let mut full: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let oauth_obj = full.get_mut("claudeAiOauth").unwrap();
    oauth_obj["accessToken"] = serde_json::Value::String(new_access.clone());
    if let Some(rt) = new_refresh {
        oauth_obj["refreshToken"] = serde_json::Value::String(rt);
    }
    if let Some(secs) = new_expires_in {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        oauth_obj["expiresAt"] = serde_json::Value::Number((now_ms + secs * 1000).into());
    }

    // Save back to keychain
    save_keychain_entry(&serde_json::to_string(&full).unwrap())?;

    diagnostics::event("auth.refresh_token success");
    eprintln!("[auth] Token refreshed successfully");
    Ok(new_access)
}

/// Read OAuth access token from "Claude Code-credentials" keychain entry.
fn get_bearer_token() -> Option<String> {
    let raw = read_keychain_entry()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let token = parsed
        .get("claudeAiOauth")?
        .get("accessToken")?
        .as_str()
        .map(|s| s.to_string());
    if token.is_none() {
        diagnostics::event("auth.bearer missing_access_token");
    }
    token
}

/// Read session cookie from "cookie.claude" keychain entry.
fn get_cookie_header() -> Option<String> {
    diagnostics::event("auth.cookie lookup_start account=cookie.claude");
    let output = Command::new("security")
        .args(["find-generic-password", "-a", "cookie.claude", "-w"])
        .output()
        .ok()?;

    if !output.status.success() {
        diagnostics::event(format!(
            "auth.cookie lookup_failed status={} stderr_bytes={}",
            output.status,
            output.stderr.len()
        ));
        return None;
    }

    let raw = String::from_utf8(output.stdout).ok()?.trim().to_string();
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let cookie = parsed.get("cookieHeader")?.as_str().map(|s| s.to_string());
    diagnostics::event(format!(
        "auth.cookie lookup_success found={}",
        cookie.is_some()
    ));
    cookie
}

fn read_keychain_entry() -> Option<String> {
    match keychain::read_generic_password(
        CLAUDE_CODE_KEYCHAIN_SERVICE,
        CLAUDE_CODE_KEYCHAIN_ACCOUNT,
    ) {
        Ok(value) => {
            diagnostics::event("auth.keychain direct_read_success service=Claude Code-credentials");
            return Some(value.trim().to_string());
        }
        Err(err) => {
            diagnostics::event(format!(
                "auth.keychain direct_read_failed service=Claude Code-credentials err={}",
                err
            ));
        }
    }

    let output = Command::new("security")
        .args([
            "find-generic-password",
            "-s",
            CLAUDE_CODE_KEYCHAIN_SERVICE,
            "-w",
        ])
        .output()
        .ok()?;

    if !output.status.success() {
        diagnostics::event(format!(
            "auth.keychain security_read_failed status={} stderr_bytes={}",
            output.status,
            output.stderr.len()
        ));
        return None;
    }

    diagnostics::event("auth.keychain security_read_success service=Claude Code-credentials");
    Some(String::from_utf8(output.stdout).ok()?.trim().to_string())
}

/// Resolve the full path to the `claude` CLI binary.
/// GUI apps on macOS don't inherit shell PATH (~/.zshrc),
/// so we search common install locations explicitly.
pub fn find_claude_binary() -> Option<std::path::PathBuf> {
    let home = dirs::home_dir()?;
    let candidates = [
        home.join(".local/bin/claude"),
        home.join(".claude/local/bin/claude"),
        std::path::PathBuf::from("/opt/homebrew/bin/claude"),
        std::path::PathBuf::from("/usr/local/bin/claude"),
    ];
    for path in &candidates {
        if path.exists() {
            diagnostics::event(format!("auth.claude_binary found path={}", path.display()));
            return Some(path.clone());
        }
    }
    // Last resort: bare "claude" — works if launched from terminal with PATH set
    diagnostics::event("auth.claude_binary not_found_using_path_lookup");
    None
}

pub fn is_claude_logged_in() -> bool {
    run_claude_auth_status()
}

fn run_claude_auth_status() -> bool {
    let claude_bin = find_claude_binary().unwrap_or_else(|| std::path::PathBuf::from("claude"));
    let output = std::process::Command::new(&claude_bin)
        .args(["auth", "status"])
        .output();

    match output {
        Ok(output) => {
            let logged_in = parse_claude_auth_status_logged_in(&output.stdout);
            diagnostics::event(format!(
                "auth.status checked claude_bin={} status={} stdout_bytes={} stderr_bytes={} logged_in={}",
                claude_bin.display(),
                output.status,
                output.stdout.len(),
                output.stderr.len(),
                logged_in
            ));
            logged_in
        }
        Err(e) => {
            diagnostics::event(format!(
                "auth.status failed claude_bin={} err={}",
                claude_bin.display(),
                e
            ));
            false
        }
    }
}

fn parse_claude_auth_status_logged_in(stdout: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(stdout) else {
        return false;
    };
    value
        .get("loggedIn")
        .and_then(|logged_in| logged_in.as_bool())
        .unwrap_or(false)
}

fn save_keychain_entry(value: &str) -> Result<(), String> {
    keychain::save_generic_password(
        CLAUDE_CODE_KEYCHAIN_SERVICE,
        CLAUDE_CODE_KEYCHAIN_ACCOUNT,
        value,
    )
}

#[cfg(target_os = "macos")]
mod keychain {
    use std::ffi::{c_char, c_void};
    use std::ptr;

    type OsStatus = i32;
    type SecKeychainRef = *mut c_void;
    type SecKeychainItemRef = *mut c_void;
    type SecKeychainAttributeList = c_void;

    const ERR_SEC_SUCCESS: OsStatus = 0;
    const ERR_SEC_ITEM_NOT_FOUND: OsStatus = -25300;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecKeychainFindGenericPassword(
            keychain: SecKeychainRef,
            service_name_length: u32,
            service_name: *const c_char,
            account_name_length: u32,
            account_name: *const c_char,
            password_length: *mut u32,
            password_data: *mut *mut c_void,
            item_ref: *mut SecKeychainItemRef,
        ) -> OsStatus;

        fn SecKeychainAddGenericPassword(
            keychain: SecKeychainRef,
            service_name_length: u32,
            service_name: *const c_char,
            account_name_length: u32,
            account_name: *const c_char,
            password_length: u32,
            password_data: *const c_void,
            item_ref: *mut SecKeychainItemRef,
        ) -> OsStatus;

        fn SecKeychainItemModifyAttributesAndData(
            item_ref: SecKeychainItemRef,
            attr_list: *const SecKeychainAttributeList,
            length: u32,
            data: *const c_void,
        ) -> OsStatus;

        fn SecKeychainItemFreeContent(
            attr_list: *mut SecKeychainAttributeList,
            data: *mut c_void,
        ) -> OsStatus;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    pub fn read_generic_password(service: &str, account: &str) -> Result<String, String> {
        let service_len = u32_len(service, "service")?;
        let account_len = u32_len(account, "account")?;
        let mut password_len = 0_u32;
        let mut password_data: *mut c_void = ptr::null_mut();
        let mut item: SecKeychainItemRef = ptr::null_mut();

        let status = unsafe {
            SecKeychainFindGenericPassword(
                ptr::null_mut(),
                service_len,
                service.as_ptr().cast(),
                account_len,
                account.as_ptr().cast(),
                &mut password_len,
                &mut password_data,
                &mut item,
            )
        };

        let result = if status == ERR_SEC_SUCCESS {
            let bytes = unsafe {
                std::slice::from_raw_parts(password_data.cast::<u8>(), password_len as usize)
            };
            String::from_utf8(bytes.to_vec()).map_err(|e| format!("Keychain UTF-8 error: {}", e))
        } else {
            Err(format!("Keychain read failed with OSStatus {}", status))
        };

        unsafe {
            if !password_data.is_null() {
                let _ = SecKeychainItemFreeContent(ptr::null_mut(), password_data);
            }
            if !item.is_null() {
                CFRelease(item.cast_const());
            }
        }

        result
    }

    pub fn save_generic_password(service: &str, account: &str, value: &str) -> Result<(), String> {
        let service_len = u32_len(service, "service")?;
        let account_len = u32_len(account, "account")?;
        let value_len = u32_len(value, "password")?;
        let mut password_len = 0_u32;
        let mut password_data: *mut c_void = ptr::null_mut();
        let mut item: SecKeychainItemRef = ptr::null_mut();

        let find_status = unsafe {
            SecKeychainFindGenericPassword(
                ptr::null_mut(),
                service_len,
                service.as_ptr().cast(),
                account_len,
                account.as_ptr().cast(),
                &mut password_len,
                &mut password_data,
                &mut item,
            )
        };

        unsafe {
            if !password_data.is_null() {
                let _ = SecKeychainItemFreeContent(ptr::null_mut(), password_data);
            }
        }

        if find_status == ERR_SEC_SUCCESS {
            let modify_status = unsafe {
                SecKeychainItemModifyAttributesAndData(
                    item,
                    ptr::null(),
                    value_len,
                    value.as_ptr().cast(),
                )
            };
            unsafe {
                if !item.is_null() {
                    CFRelease(item.cast_const());
                }
            }
            return if modify_status == ERR_SEC_SUCCESS {
                Ok(())
            } else {
                Err(format!(
                    "Keychain update failed with OSStatus {}",
                    modify_status
                ))
            };
        }

        unsafe {
            if !item.is_null() {
                CFRelease(item.cast_const());
            }
        }

        if find_status != ERR_SEC_ITEM_NOT_FOUND {
            return Err(format!(
                "Keychain lookup failed with OSStatus {}",
                find_status
            ));
        }

        let add_status = unsafe {
            SecKeychainAddGenericPassword(
                ptr::null_mut(),
                service_len,
                service.as_ptr().cast(),
                account_len,
                account.as_ptr().cast(),
                value_len,
                value.as_ptr().cast(),
                ptr::null_mut(),
            )
        };

        if add_status == ERR_SEC_SUCCESS {
            Ok(())
        } else {
            Err(format!("Keychain add failed with OSStatus {}", add_status))
        }
    }

    fn u32_len(value: &str, label: &str) -> Result<u32, String> {
        u32::try_from(value.len()).map_err(|_| format!("Keychain {} is too large", label))
    }
}

#[cfg(not(target_os = "macos"))]
mod keychain {
    pub fn read_generic_password(_service: &str, _account: &str) -> Result<String, String> {
        Err("Keychain is only available on macOS".to_string())
    }

    pub fn save_generic_password(
        _service: &str,
        _account: &str,
        _value: &str,
    ) -> Result<(), String> {
        Err("Keychain is only available on macOS".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_auth_status_logged_in_flag() {
        assert!(parse_claude_auth_status_logged_in(
            br#"{"loggedIn":true,"authMethod":"oauth"}"#
        ));
        assert!(!parse_claude_auth_status_logged_in(
            br#"{"loggedIn":false,"authMethod":"none"}"#
        ));
        assert!(!parse_claude_auth_status_logged_in(b"not-json"));
        assert!(!parse_claude_auth_status_logged_in(
            br#"{"authMethod":"oauth"}"#
        ));
    }
}
