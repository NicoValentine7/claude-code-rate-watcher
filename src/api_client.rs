use crate::auth::{self, AuthCredential};
use crate::diagnostics;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const USAGE_API_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const MESSAGES_API_URL: &str = "https://api.anthropic.com/v1/messages";
const USER_AGENT: &str = concat!("claude-code-rate-watcher/", env!("CARGO_PKG_VERSION"));
const CACHE_TTL_ACTIVE: Duration = Duration::from_secs(90);
const CACHE_TTL_IDLE: Duration = Duration::from_secs(300);
const MANUAL_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);
const AUTH_FAILURE_BACKOFF: Duration = Duration::from_secs(6 * 3600);
/// Backoff durations for consecutive 429 errors: 15s, 30s, 60s, 120s, 300s
const RATE_LIMIT_BACKOFFS: [u64; 5] = [15, 30, 60, 120, 300];

#[derive(Debug, Clone, Copy)]
struct BackoffPolicy {
    steps: &'static [u64],
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        Self {
            steps: &RATE_LIMIT_BACKOFFS,
        }
    }
}

impl BackoffPolicy {
    fn duration_for_retry_count(&self, retry_count: u32) -> Duration {
        let idx = (retry_count as usize).min(self.steps.len().saturating_sub(1));
        Duration::from_secs(self.steps[idx])
    }
}

/// Rate limit data from the API.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ApiRateLimitData {
    /// 5-hour utilization percentage (0-100)
    pub five_hour_percent: Option<u32>,
    /// 7-day utilization percentage (0-100)
    pub seven_day_percent: Option<u32>,
    /// 5-hour reset time (ISO 8601 or unix timestamp)
    pub five_hour_resets_at: Option<String>,
    /// 7-day reset time
    pub seven_day_resets_at: Option<String>,
    /// Whether data came from the API (true) or unavailable (false)
    pub is_live: bool,
    /// Whether authentication credentials are missing
    pub auth_missing: bool,
    /// Short error message for UI display
    pub error_message: Option<String>,
    /// Technical error detail (HTTP status, response body)
    pub error_detail: Option<String>,
    /// Consecutive failure count
    pub retry_count: u32,
    /// When the next retry will happen (ISO 8601), for UI countdown
    pub retry_at: Option<String>,
    /// Suggest user to re-login manually (after auth status didn't help)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub suggest_relogin: bool,
}

impl ApiRateLimitData {
    pub fn has_rate_limits(&self) -> bool {
        self.five_hour_percent.is_some() || self.seven_day_percent.is_some()
    }

    pub fn diagnostic_summary(&self) -> String {
        format!(
            "live={} auth_missing={} has_5h={} has_7d={} retry_count={} retry_at={} suggest_relogin={} error_message={} error_detail={}",
            self.is_live,
            self.auth_missing,
            self.five_hour_percent.is_some(),
            self.seven_day_percent.is_some(),
            self.retry_count,
            self.retry_at.as_deref().unwrap_or("none"),
            self.suggest_relogin,
            self.error_message.as_deref().unwrap_or("none"),
            self.error_detail
                .as_deref()
                .map(|detail| diagnostics::preview(detail, 180))
                .unwrap_or_else(|| "none".to_string())
        )
    }
}

#[derive(Deserialize)]
struct UsageResponse {
    five_hour: Option<UsageWindow>,
    seven_day: Option<UsageWindow>,
}

#[derive(Deserialize)]
struct UsageWindow {
    utilization: f64,
    resets_at: Option<String>,
}

/// Error info from an API call attempt.
struct ApiError {
    message: String,
    detail: String,
    is_auth_error: bool,
    is_rate_limited: bool,
}

trait RateLimitHttpClient: Send + Sync {
    fn usage(&self, credential: &AuthCredential) -> Result<ApiRateLimitData, ApiError>;
    fn haiku_probe(&self, bearer_token: &str) -> Result<ApiRateLimitData, ApiError>;
}

struct UreqRateLimitHttpClient;

impl RateLimitHttpClient for UreqRateLimitHttpClient {
    fn usage(&self, credential: &AuthCredential) -> Result<ApiRateLimitData, ApiError> {
        try_usage_api(credential)
    }

    fn haiku_probe(&self, bearer_token: &str) -> Result<ApiRateLimitData, ApiError> {
        try_haiku_probe(bearer_token)
    }
}

/// Shared state for API rate limit data with caching.
#[derive(Clone)]
pub struct ApiPoller {
    // Lock ordering: clear_statusline and try_fetch hold `data` while briefly
    // taking `last_fetch`/`cache_ttl`. Always acquire `data` first and the
    // others afterward (never the reverse) to keep the poller deadlock-free.
    data: Arc<Mutex<ApiRateLimitData>>,
    /// Last successfully fetched data (kept across errors for fallback display)
    last_good: Arc<Mutex<Option<ApiRateLimitData>>>,
    last_fetch: Arc<Mutex<Option<Instant>>>,
    cache_ttl: Arc<Mutex<Duration>>,
    /// Whether the UI is actively being viewed (popover open)
    is_active: Arc<Mutex<bool>>,
    /// Whether statusline integration is providing fresh data
    statusline_fresh: Arc<Mutex<bool>>,
    /// Source of the current Claude data, used to invalidate statusline data safely.
    data_source: Arc<Mutex<Option<ClaudeDataSource>>>,
    /// Last manual refresh timestamp (for cooldown throttling)
    last_manual_refresh: Arc<Mutex<Option<Instant>>>,
    credentials: Arc<dyn auth::CredentialProvider>,
    http: Arc<dyn RateLimitHttpClient>,
    backoff: BackoffPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaudeDataSource {
    Api,
    StatusLine,
}

impl ApiPoller {
    pub fn new() -> Self {
        Self::new_with_credentials(Arc::new(auth::KeychainCredentialProvider))
    }

    pub fn new_with_credentials(credentials: Arc<dyn auth::CredentialProvider>) -> Self {
        Self::new_with_dependencies(
            credentials,
            Arc::new(UreqRateLimitHttpClient),
            BackoffPolicy::default(),
        )
    }

    fn new_with_dependencies(
        credentials: Arc<dyn auth::CredentialProvider>,
        http: Arc<dyn RateLimitHttpClient>,
        backoff: BackoffPolicy,
    ) -> Self {
        Self {
            data: Arc::new(Mutex::new(ApiRateLimitData::default())),
            last_good: Arc::new(Mutex::new(None)),
            last_fetch: Arc::new(Mutex::new(None)),
            cache_ttl: Arc::new(Mutex::new(CACHE_TTL_ACTIVE)),
            is_active: Arc::new(Mutex::new(false)),
            statusline_fresh: Arc::new(Mutex::new(false)),
            data_source: Arc::new(Mutex::new(None)),
            last_manual_refresh: Arc::new(Mutex::new(None)),
            credentials,
            http,
            backoff,
        }
    }

    /// Set whether the popover is actively visible.
    /// When idle, polling interval is extended to reduce API load.
    pub fn set_active(&self, active: bool) {
        *self.is_active.lock().unwrap() = active;
        diagnostics::event(format!("api.set_active active={}", active));
    }

    /// Update data from statusline (called when ccrw-rate-data.json changes).
    pub fn set_statusline_data(&self, data: ApiRateLimitData) {
        *self.statusline_fresh.lock().unwrap() = true;
        diagnostics::event(format!(
            "api.statusline_data.set {}",
            data.diagnostic_summary()
        ));
        self.store_success(data, ClaudeDataSource::StatusLine);
        eprintln!("[api] Updated from statusline data");
    }

    /// Mark statusline data as stale (e.g., file too old).
    pub fn clear_statusline(&self) {
        *self.statusline_fresh.lock().unwrap() = false;
        let was_using_statusline =
            *self.data_source.lock().unwrap() == Some(ClaudeDataSource::StatusLine);
        if was_using_statusline {
            let mut data = self.data.lock().unwrap();
            if data.is_live {
                data.is_live = false;
                data.error_message = Some("StatusLine data is stale".to_string());
                data.error_detail = None;
                data.retry_at = None;
                data.suggest_relogin = false;
            }
            *self.last_fetch.lock().unwrap() = None;
        }
        diagnostics::event(format!(
            "api.statusline_data.clear was_using_statusline={}",
            was_using_statusline
        ));
    }

    pub fn get_data(&self) -> ApiRateLimitData {
        let data = self.data.lock().unwrap().clone();
        if data.is_live {
            return data;
        }
        // On error, return last successful data with a stale marker
        if let Some(good) = self.last_good.lock().unwrap().as_ref() {
            let mut stale = good.clone();
            stale.error_message = data.error_message;
            stale.error_detail = data.error_detail;
            stale.retry_count = data.retry_count;
            stale.retry_at = data.retry_at;
            // Keep the values but mark as not-live so UI can show "stale" badge
            stale.is_live = false;
            return stale;
        }
        data
    }

    /// Invalidate the cache so the next `poll()` actually contacts the API.
    ///
    /// After an auth/refresh failure, `store_auth_failure` parks the poller on a
    /// multi-hour backoff (`AUTH_FAILURE_BACKOFF`). When the user re-authenticates
    /// (e.g. via the "Login with Claude Code" button), the freshly stored
    /// credentials must be picked up immediately instead of waiting out that
    /// backoff — so clear `last_fetch` and any stale statusline freshness flag.
    pub fn invalidate_cache(&self) {
        *self.last_fetch.lock().unwrap() = None;
        *self.statusline_fresh.lock().unwrap() = false;
        diagnostics::event("api.cache.invalidate");
    }

    /// Force a refresh, bypassing cache TTL and statusline.
    /// Returns `true` if the API was actually called, `false` if cooldown is active.
    pub fn force_poll(&self) -> bool {
        {
            let last = self.last_manual_refresh.lock().unwrap();
            if let Some(t) = *last
                && t.elapsed() < MANUAL_REFRESH_COOLDOWN
            {
                diagnostics::event(format!(
                    "api.force_poll.cooldown remaining_secs={}",
                    (MANUAL_REFRESH_COOLDOWN - t.elapsed()).as_secs()
                ));
                return false;
            }
        }

        diagnostics::event("api.force_poll.start");
        *self.last_manual_refresh.lock().unwrap() = Some(Instant::now());

        // Temporarily bypass statusline and cache
        let was_fresh = *self.statusline_fresh.lock().unwrap();
        *self.statusline_fresh.lock().unwrap() = false;
        *self.last_fetch.lock().unwrap() = None;

        self.poll();

        // Restore statusline_fresh if it was set
        if was_fresh {
            *self.statusline_fresh.lock().unwrap() = true;
        }

        true
    }

    /// Returns remaining cooldown seconds for manual refresh, or `None` if ready.
    pub fn get_cooldown_remaining(&self) -> Option<u64> {
        let last = self.last_manual_refresh.lock().unwrap();
        if let Some(t) = *last {
            let elapsed = t.elapsed();
            if elapsed < MANUAL_REFRESH_COOLDOWN {
                return Some((MANUAL_REFRESH_COOLDOWN - elapsed).as_secs());
            }
        }
        None
    }

    /// Fetch rate limit data from the API.
    /// Skips API call if statusline is providing fresh data.
    pub fn poll(&self) {
        // Skip API polling if statusline data is fresh
        if *self.statusline_fresh.lock().unwrap() {
            diagnostics::event("api.poll.skip statusline_fresh=true");
            return;
        }

        // Check cache TTL
        {
            let last = self.last_fetch.lock().unwrap();
            let ttl = *self.cache_ttl.lock().unwrap();
            if let Some(t) = *last
                && t.elapsed() < ttl
            {
                diagnostics::event(format!(
                    "api.poll.skip cache_ttl_remaining_secs={}",
                    (ttl - t.elapsed()).as_secs()
                ));
                return;
            }
        }

        if !self.credentials.refresh_session_status() {
            diagnostics::event("api.poll.auth_missing claude_status_logged_out");
            let mut data = self.data.lock().unwrap();
            data.auth_missing = true;
            data.is_live = false;
            data.error_message = Some("Claude Code is logged out".into());
            data.error_detail = None;
            data.retry_count += 1;
            data.retry_at = None;
            data.suggest_relogin = true;
            drop(data);
            self.store_auth_failure();
            return;
        }

        diagnostics::event("api.poll.start");
        let credential = match self.credentials.get_credential() {
            Some(c) => c,
            None => {
                let mut data = self.data.lock().unwrap();
                data.auth_missing = true;
                data.is_live = false;
                data.error_message = Some("No credentials found".into());
                eprintln!("[api] No credentials found in keychain");
                diagnostics::event("api.poll.auth_missing no_credentials");
                self.store_auth_failure();
                return;
            }
        };
        diagnostics::event(format!(
            "api.poll.credential_found kind={}",
            credential.kind()
        ));

        // Check if token is expired before making API calls
        if let AuthCredential::Bearer(_) = &credential
            && self.credentials.is_token_expired()
        {
            diagnostics::event("api.poll.token_expired refresh_attempt=true");
            eprintln!("[api] Token expired, attempting refresh...");
            match self.credentials.refresh_token() {
                Ok(_) => {
                    diagnostics::event("api.poll.token_refresh_success");
                    eprintln!("[api] Token refreshed, retrying with new credential");
                    // Re-read credential after refresh
                    if let Some(new_cred) = self.credentials.get_credential() {
                        diagnostics::event(format!(
                            "api.poll.retry_after_refresh kind={}",
                            new_cred.kind()
                        ));
                        self.try_fetch(&new_cred);
                        return;
                    }
                }
                Err(e) => {
                    diagnostics::event(format!(
                        "api.poll.token_refresh_failed err={}",
                        diagnostics::preview(&e, 180)
                    ));
                    eprintln!("[api] Token refresh failed: {}", e);
                    let mut data = self.data.lock().unwrap();
                    data.auth_missing = true;
                    data.is_live = false;
                    data.error_message = Some("Token refresh failed".into());
                    data.error_detail = Some(e);
                    data.retry_count += 1;
                    data.suggest_relogin = true;
                    drop(data);
                    self.store_auth_failure();
                    return;
                }
            }
        }

        self.try_fetch(&credential);
    }

    fn store_success(&self, result: ApiRateLimitData, source: ClaudeDataSource) {
        diagnostics::event(format!(
            "api.store_success source={:?} {}",
            source,
            result.diagnostic_summary()
        ));
        *self.last_good.lock().unwrap() = Some(result.clone());
        *self.data.lock().unwrap() = result;
        *self.data_source.lock().unwrap() = Some(source);
        *self.last_fetch.lock().unwrap() = Some(Instant::now());
        let active = *self.is_active.lock().unwrap();
        *self.cache_ttl.lock().unwrap() = if active {
            CACHE_TTL_ACTIVE
        } else {
            CACHE_TTL_IDLE
        };
    }

    fn store_auth_failure(&self) {
        *self.last_fetch.lock().unwrap() = Some(Instant::now());
        *self.cache_ttl.lock().unwrap() = AUTH_FAILURE_BACKOFF;
        diagnostics::event(format!(
            "api.store_auth_failure backoff_secs={}",
            AUTH_FAILURE_BACKOFF.as_secs()
        ));
    }

    fn try_fetch(&self, credential: &AuthCredential) {
        let mut effective_credential = credential.clone();
        diagnostics::event(format!(
            "api.try_fetch.start credential_kind={}",
            effective_credential.kind()
        ));

        // Try /api/oauth/usage first
        match self.http.usage(&effective_credential) {
            Ok(result) => {
                diagnostics::event(format!("api.usage.success {}", result.diagnostic_summary()));
                self.store_success(result, ClaudeDataSource::Api);
                return;
            }
            Err(err) => {
                diagnostics::event(format!(
                    "api.usage.failure message={} detail={} auth_error={} rate_limited={}",
                    err.message,
                    diagnostics::preview(&err.detail, 180),
                    err.is_auth_error,
                    err.is_rate_limited
                ));
                eprintln!(
                    "[api] /api/oauth/usage failed: {} — {}",
                    err.message, err.detail
                );

                if err.is_auth_error {
                    // Try refresh and retry once
                    if matches!(&effective_credential, AuthCredential::Bearer(_))
                        && self.credentials.refresh_token().is_ok()
                        && let Some(new_cred) = self.credentials.get_credential()
                    {
                        diagnostics::event("api.usage.auth_error refresh_success retry=true");
                        effective_credential = new_cred.clone();
                        if let Ok(result) = self.http.usage(&new_cred) {
                            diagnostics::event(format!(
                                "api.usage.retry_success {}",
                                result.diagnostic_summary()
                            ));
                            self.store_success(result, ClaudeDataSource::Api);
                            return;
                        }
                        diagnostics::event("api.usage.retry_failed");
                    }
                }

                if err.is_rate_limited {
                    let current_count = self.data.lock().unwrap().retry_count;

                    // First 429: try `claude auth status` to refresh session
                    if current_count == 0 {
                        diagnostics::event("api.usage.rate_limited auth_status_attempt=true");
                        eprintln!(
                            "[api] 429 received, running `claude auth status` to refresh session..."
                        );
                        if self.credentials.refresh_session_status() {
                            diagnostics::event("api.usage.auth_status_success retry=true");
                            eprintln!("[api] `claude auth status` succeeded, retrying API call...");
                            // Re-read credential and retry immediately
                            if let Some(new_cred) = self.credentials.get_credential()
                                && let Ok(result) = self.http.usage(&new_cred)
                            {
                                diagnostics::event(format!(
                                    "api.usage.retry_after_auth_status_success {}",
                                    result.diagnostic_summary()
                                ));
                                self.store_success(result, ClaudeDataSource::Api);
                                return;
                            }
                            diagnostics::event("api.usage.retry_after_auth_status_failed");
                            eprintln!("[api] Retry after `claude auth status` still failed");
                        } else {
                            diagnostics::event("api.usage.auth_status_failed");
                            eprintln!("[api] `claude auth status` failed");
                        }
                    }

                    let backoff = self.backoff.duration_for_retry_count(current_count);
                    let retry_at =
                        chrono::Utc::now() + chrono::Duration::seconds(backoff.as_secs() as i64);
                    let mut data = self.data.lock().unwrap();
                    data.is_live = false;
                    data.error_message = Some("Rate limited (429)".into());
                    data.error_detail = Some(err.detail);
                    data.retry_count += 1;
                    data.retry_at = Some(retry_at.to_rfc3339());
                    data.suggest_relogin = true;
                    *self.last_fetch.lock().unwrap() = Some(Instant::now());
                    *self.cache_ttl.lock().unwrap() = backoff;
                    diagnostics::event(format!(
                        "api.usage.rate_limit_backoff retry_count={} backoff_secs={} retry_at={}",
                        data.retry_count,
                        backoff.as_secs(),
                        data.retry_at.as_deref().unwrap_or("none")
                    ));
                    return;
                }
            }
        }

        // Fallback: Haiku probe (Bearer token only)
        if let AuthCredential::Bearer(token) = &effective_credential {
            diagnostics::event("api.haiku_probe.start");
            match self.http.haiku_probe(token) {
                Ok(result) => {
                    diagnostics::event(format!(
                        "api.haiku_probe.success {}",
                        result.diagnostic_summary()
                    ));
                    self.store_success(result, ClaudeDataSource::Api);
                }
                Err(err) => {
                    diagnostics::event(format!(
                        "api.haiku_probe.failure message={} detail={} auth_error={} rate_limited={}",
                        err.message,
                        diagnostics::preview(&err.detail, 180),
                        err.is_auth_error,
                        err.is_rate_limited
                    ));
                    eprintln!("[api] Haiku probe failed: {} — {}", err.message, err.detail);

                    if err.is_auth_error {
                        // Last resort: try refresh
                        match self.credentials.refresh_token() {
                            Ok(_) => {
                                diagnostics::event(
                                    "api.haiku_probe.auth_error refresh_success retry=true",
                                );
                                if let Some(AuthCredential::Bearer(new_token)) =
                                    self.credentials.get_credential()
                                    && let Ok(result) = self.http.haiku_probe(&new_token)
                                {
                                    diagnostics::event(format!(
                                        "api.haiku_probe.retry_success {}",
                                        result.diagnostic_summary()
                                    ));
                                    self.store_success(result, ClaudeDataSource::Api);
                                    return;
                                }
                                diagnostics::event("api.haiku_probe.retry_failed");
                            }
                            Err(e) => {
                                diagnostics::event(format!(
                                    "api.haiku_probe.refresh_failed err={}",
                                    diagnostics::preview(&e, 180)
                                ));
                                eprintln!("[api] Refresh failed after Haiku 401: {}", e);
                                let mut data = self.data.lock().unwrap();
                                data.auth_missing = true;
                                data.is_live = false;
                                data.error_message = Some("Login required".into());
                                data.error_detail = Some(format!("Refresh failed: {}", e));
                                data.retry_count += 1;
                                return;
                            }
                        }
                    }

                    // Both methods failed with non-auth error
                    let mut data = self.data.lock().unwrap();
                    data.is_live = false;
                    data.error_message = Some(err.message);
                    data.error_detail = Some(err.detail);
                    data.retry_count += 1;
                    *self.last_fetch.lock().unwrap() = Some(Instant::now());
                }
            }
        } else {
            // Cookie-based auth, usage API failed, no Haiku fallback
            diagnostics::event("api.cookie_no_haiku_fallback");
            let mut data = self.data.lock().unwrap();
            data.is_live = false;
            data.error_message = Some("API unavailable".into());
            data.retry_count += 1;
            *self.last_fetch.lock().unwrap() = Some(Instant::now());
        }
    }
}

fn build_agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .build(),
    )
}

/// Call GET /api/oauth/usage
fn try_usage_api(credential: &AuthCredential) -> Result<ApiRateLimitData, ApiError> {
    let agent = build_agent();

    let mut request = agent
        .get(USAGE_API_URL)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("User-Agent", USER_AGENT);

    request = match credential {
        AuthCredential::Bearer(token) => {
            request.header("Authorization", &format!("Bearer {}", token))
        }
        AuthCredential::Cookie(cookie) => request.header("Cookie", cookie),
    };

    let mut response = request.call().map_err(|e| {
        let (msg, detail, is_auth, is_rate) = classify_ureq_error(&e);
        ApiError {
            message: msg,
            detail,
            is_auth_error: is_auth,
            is_rate_limited: is_rate,
        }
    })?;

    let body: UsageResponse = response.body_mut().read_json().map_err(|e| ApiError {
        message: "Invalid response".into(),
        detail: format!("JSON parse error: {}", e),
        is_auth_error: false,
        is_rate_limited: false,
    })?;

    Ok(ApiRateLimitData {
        five_hour_percent: body
            .five_hour
            .as_ref()
            .map(|w| w.utilization.round() as u32),
        seven_day_percent: body
            .seven_day
            .as_ref()
            .map(|w| w.utilization.round() as u32),
        five_hour_resets_at: body.five_hour.as_ref().and_then(|w| w.resets_at.clone()),
        seven_day_resets_at: body.seven_day.as_ref().and_then(|w| w.resets_at.clone()),
        is_live: true,
        auth_missing: false,
        error_message: None,
        error_detail: None,
        retry_count: 0,
        retry_at: None,
        suggest_relogin: false,
    })
}

/// Haiku probe: send minimal request, read unified rate limit headers.
fn try_haiku_probe(bearer_token: &str) -> Result<ApiRateLimitData, ApiError> {
    let agent = build_agent();

    let response = agent
        .post(MESSAGES_API_URL)
        .header("Authorization", &format!("Bearer {}", bearer_token))
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("anthropic-version", "2023-06-01")
        .send_json(serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "h"}]
        }))
        .map_err(|e| {
            let (msg, detail, is_auth, is_rate) = classify_ureq_error(&e);
            ApiError {
                message: msg,
                detail,
                is_auth_error: is_auth,
                is_rate_limited: is_rate,
            }
        })?;

    let headers = response.headers();

    let get_header = |name: &str| -> Option<String> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
    };

    let h5_util: Option<u32> = get_header("anthropic-ratelimit-unified-5h-utilization")
        .and_then(|v| v.parse::<f64>().ok())
        .map(|v| (v * 100.0).round() as u32);

    let h7_util: Option<u32> = get_header("anthropic-ratelimit-unified-7d-utilization")
        .and_then(|v| v.parse::<f64>().ok())
        .map(|v| (v * 100.0).round() as u32);

    let h5_reset = get_header("anthropic-ratelimit-unified-5h-reset");
    let h7_reset = get_header("anthropic-ratelimit-unified-7d-reset");

    if h5_util.is_some() || h7_util.is_some() {
        Ok(ApiRateLimitData {
            five_hour_percent: h5_util,
            seven_day_percent: h7_util,
            five_hour_resets_at: h5_reset,
            seven_day_resets_at: h7_reset,
            is_live: true,
            auth_missing: false,
            error_message: None,
            error_detail: None,
            retry_count: 0,
            retry_at: None,
            suggest_relogin: false,
        })
    } else {
        Err(ApiError {
            message: "No rate limit headers".into(),
            detail: "Haiku probe succeeded but no unified rate limit headers found".into(),
            is_auth_error: false,
            is_rate_limited: false,
        })
    }
}

fn classify_ureq_error(err: &ureq::Error) -> (String, String, bool, bool) {
    match err {
        ureq::Error::StatusCode(status) => {
            let code = *status;
            let is_auth = code == 401 || code == 403;
            let is_rate = code == 429;
            let msg = if is_auth {
                "Authentication error".to_string()
            } else if is_rate {
                "Rate limited (429)".to_string()
            } else {
                format!("HTTP {}", code)
            };
            let detail = format!("HTTP {} from API", code);
            (msg, detail, is_auth, is_rate)
        }
        _ => {
            let detail = format!("{}", err);
            ("Network error".to_string(), detail, false, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct FakeCredentials {
        credential: Option<AuthCredential>,
        expired: AtomicBool,
        refresh_error: Option<String>,
        credential_calls: AtomicUsize,
        refresh_calls: AtomicUsize,
        status_logged_in: AtomicBool,
    }

    impl FakeCredentials {
        fn new(credential: Option<AuthCredential>, expired: bool) -> Self {
            Self {
                credential,
                expired: AtomicBool::new(expired),
                refresh_error: None,
                credential_calls: AtomicUsize::new(0),
                refresh_calls: AtomicUsize::new(0),
                status_logged_in: AtomicBool::new(true),
            }
        }

        fn with_refresh_error(mut self, error: &str) -> Self {
            self.refresh_error = Some(error.to_string());
            self
        }

        /// Simulate the user re-authenticating: the stored token is fresh again.
        fn set_expired(&self, expired: bool) {
            self.expired.store(expired, Ordering::SeqCst);
        }

        fn set_status_logged_in(&self, logged_in: bool) {
            self.status_logged_in.store(logged_in, Ordering::SeqCst);
        }
    }

    impl auth::CredentialProvider for FakeCredentials {
        fn get_credential(&self) -> Option<AuthCredential> {
            self.credential_calls.fetch_add(1, Ordering::SeqCst);
            self.credential.clone()
        }

        fn is_token_expired(&self) -> bool {
            self.expired.load(Ordering::SeqCst)
        }

        fn refresh_token(&self) -> Result<String, String> {
            self.refresh_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(error) = &self.refresh_error {
                return Err(error.clone());
            }
            Ok("refreshed-token".to_string())
        }

        fn refresh_session_status(&self) -> bool {
            self.status_logged_in.load(Ordering::SeqCst)
        }
    }

    struct FakeHttp {
        usage_calls: AtomicUsize,
        data: ApiRateLimitData,
    }

    impl RateLimitHttpClient for FakeHttp {
        fn usage(&self, _credential: &AuthCredential) -> Result<ApiRateLimitData, ApiError> {
            self.usage_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.data.clone())
        }

        fn haiku_probe(&self, _bearer_token: &str) -> Result<ApiRateLimitData, ApiError> {
            panic!("haiku probe should not be called when usage API succeeds");
        }
    }

    #[test]
    fn backoff_policy_caps_at_last_step() {
        let policy = BackoffPolicy::default();
        assert_eq!(policy.duration_for_retry_count(0), Duration::from_secs(15));
        assert_eq!(policy.duration_for_retry_count(2), Duration::from_secs(60));
        assert_eq!(
            policy.duration_for_retry_count(99),
            Duration::from_secs(300)
        );
    }

    #[test]
    fn poll_uses_injected_credentials_and_http_client() {
        let credentials = Arc::new(FakeCredentials::new(
            Some(AuthCredential::Bearer("token".to_string())),
            false,
        ));
        let http = Arc::new(FakeHttp {
            usage_calls: AtomicUsize::new(0),
            data: ApiRateLimitData {
                five_hour_percent: Some(42),
                is_live: true,
                ..Default::default()
            },
        });
        let poller = ApiPoller::new_with_dependencies(
            credentials.clone(),
            http.clone(),
            BackoffPolicy::default(),
        );

        poller.poll();

        assert_eq!(http.usage_calls.load(Ordering::SeqCst), 1);
        assert_eq!(poller.get_data().five_hour_percent, Some(42));
    }

    #[test]
    fn rate_limit_data_requires_at_least_one_window_value() {
        assert!(!ApiRateLimitData::default().has_rate_limits());

        assert!(
            ApiRateLimitData {
                five_hour_percent: Some(0),
                ..Default::default()
            }
            .has_rate_limits()
        );

        assert!(
            ApiRateLimitData {
                seven_day_percent: Some(0),
                ..Default::default()
            }
            .has_rate_limits()
        );
    }

    #[test]
    fn poll_sets_auth_missing_without_credentials() {
        let credentials = Arc::new(FakeCredentials::new(None, false));
        let http = Arc::new(FakeHttp {
            usage_calls: AtomicUsize::new(0),
            data: ApiRateLimitData::default(),
        });
        let poller = ApiPoller::new_with_dependencies(
            credentials.clone(),
            http.clone(),
            BackoffPolicy::default(),
        );

        poller.poll();

        let data = poller.get_data();
        assert_eq!(http.usage_calls.load(Ordering::SeqCst), 0);
        assert!(data.auth_missing);
        assert_eq!(data.error_message.as_deref(), Some("No credentials found"));

        poller.poll();

        assert_eq!(credentials.credential_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn poll_skips_keychain_when_claude_status_is_logged_out() {
        let credentials = Arc::new(FakeCredentials::new(
            Some(AuthCredential::Bearer("token".to_string())),
            false,
        ));
        credentials.set_status_logged_in(false);
        let http = Arc::new(FakeHttp {
            usage_calls: AtomicUsize::new(0),
            data: ApiRateLimitData::default(),
        });
        let poller = ApiPoller::new_with_dependencies(
            credentials.clone(),
            http.clone(),
            BackoffPolicy::default(),
        );

        poller.poll();

        let data = poller.get_data();
        assert_eq!(credentials.credential_calls.load(Ordering::SeqCst), 0);
        assert_eq!(http.usage_calls.load(Ordering::SeqCst), 0);
        assert!(data.auth_missing);
        assert_eq!(
            data.error_message.as_deref(),
            Some("Claude Code is logged out")
        );
    }

    #[test]
    fn clear_statusline_marks_statusline_data_stale_and_forces_api_poll() {
        let credentials = Arc::new(FakeCredentials::new(
            Some(AuthCredential::Bearer("token".to_string())),
            false,
        ));
        let http = Arc::new(FakeHttp {
            usage_calls: AtomicUsize::new(0),
            data: ApiRateLimitData {
                five_hour_percent: Some(42),
                is_live: true,
                ..Default::default()
            },
        });
        let poller =
            ApiPoller::new_with_dependencies(credentials, http.clone(), BackoffPolicy::default());

        poller.set_statusline_data(ApiRateLimitData {
            five_hour_percent: Some(80),
            is_live: true,
            ..Default::default()
        });
        poller.clear_statusline();

        let stale = poller.get_data();
        assert_eq!(stale.five_hour_percent, Some(80));
        assert!(!stale.is_live);
        assert_eq!(
            stale.error_message.as_deref(),
            Some("StatusLine data is stale")
        );

        poller.poll();

        assert_eq!(http.usage_calls.load(Ordering::SeqCst), 1);
        let data = poller.get_data();
        assert_eq!(data.five_hour_percent, Some(42));
        assert!(data.is_live);
    }

    #[test]
    fn token_refresh_failure_backs_off_before_retrying_keychain() {
        let credentials = Arc::new(
            FakeCredentials::new(Some(AuthCredential::Bearer("token".to_string())), true)
                .with_refresh_error("refresh failed"),
        );
        let http = Arc::new(FakeHttp {
            usage_calls: AtomicUsize::new(0),
            data: ApiRateLimitData::default(),
        });
        let poller = ApiPoller::new_with_dependencies(
            credentials.clone(),
            http.clone(),
            BackoffPolicy::default(),
        );

        poller.poll();

        let data = poller.get_data();
        assert!(data.auth_missing);
        assert_eq!(data.error_message.as_deref(), Some("Token refresh failed"));
        assert!(data.suggest_relogin);
        assert_eq!(credentials.refresh_calls.load(Ordering::SeqCst), 1);

        poller.poll();

        assert_eq!(credentials.refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(http.usage_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn invalidate_cache_forces_next_poll_to_hit_api() {
        let credentials = Arc::new(FakeCredentials::new(
            Some(AuthCredential::Bearer("token".to_string())),
            false,
        ));
        let http = Arc::new(FakeHttp {
            usage_calls: AtomicUsize::new(0),
            data: ApiRateLimitData {
                five_hour_percent: Some(42),
                is_live: true,
                ..Default::default()
            },
        });
        let poller =
            ApiPoller::new_with_dependencies(credentials, http.clone(), BackoffPolicy::default());

        poller.poll();
        assert_eq!(http.usage_calls.load(Ordering::SeqCst), 1);

        // Within the cache TTL a second poll is a no-op.
        poller.poll();
        assert_eq!(http.usage_calls.load(Ordering::SeqCst), 1);

        // Invalidating the cache lets the next poll reach the API again.
        poller.invalidate_cache();
        poller.poll();
        assert_eq!(http.usage_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn relogin_recovers_after_auth_failure_backoff() {
        // Expired token + failing refresh → auth_missing and a long backoff.
        let credentials = Arc::new(
            FakeCredentials::new(Some(AuthCredential::Bearer("token".to_string())), true)
                .with_refresh_error("refresh failed"),
        );
        let http = Arc::new(FakeHttp {
            usage_calls: AtomicUsize::new(0),
            data: ApiRateLimitData {
                five_hour_percent: Some(42),
                is_live: true,
                ..Default::default()
            },
        });
        let poller = ApiPoller::new_with_dependencies(
            credentials.clone(),
            http.clone(),
            BackoffPolicy::default(),
        );

        poller.poll();
        assert!(poller.get_data().auth_missing);
        assert_eq!(credentials.refresh_calls.load(Ordering::SeqCst), 1);

        // The user re-authenticates: the stored token is valid again. Without
        // invalidating the cache, the backoff still gates polling, so the fresh
        // credentials would be ignored — this is the bug the fix addresses.
        credentials.set_expired(false);
        poller.poll();
        assert_eq!(http.usage_calls.load(Ordering::SeqCst), 0);

        // After invalidating the cache (as the login-success path does), the
        // next poll reaches the API and recovers live data.
        poller.invalidate_cache();
        poller.poll();
        assert_eq!(http.usage_calls.load(Ordering::SeqCst), 1);
        let data = poller.get_data();
        assert!(data.is_live);
        assert!(!data.auth_missing);
        assert_eq!(data.five_hour_percent, Some(42));
    }

    #[test]
    fn clear_statusline_keeps_api_cache_when_api_is_source() {
        let credentials = Arc::new(FakeCredentials::new(
            Some(AuthCredential::Bearer("token".to_string())),
            false,
        ));
        let http = Arc::new(FakeHttp {
            usage_calls: AtomicUsize::new(0),
            data: ApiRateLimitData {
                five_hour_percent: Some(42),
                is_live: true,
                ..Default::default()
            },
        });
        let poller =
            ApiPoller::new_with_dependencies(credentials, http.clone(), BackoffPolicy::default());

        poller.poll();
        poller.clear_statusline();
        poller.poll();

        assert_eq!(http.usage_calls.load(Ordering::SeqCst), 1);
        assert!(poller.get_data().is_live);
    }
}
