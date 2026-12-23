use crate::{credentials, settings, storage};
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct ProviderUsage {
    pub session_pct: f64,
    pub session_resets_at: Option<DateTime<Utc>>,
    pub weekly_pct: f64,
    pub weekly_resets_at: Option<DateTime<Utc>>,
    /// そのリミット窓がAPIレスポンスに存在するか。
    /// Codexは一時的に5時間窓が返らないため、0%とは区別して保持する。
    pub session_available: bool,
    pub weekly_available: bool,
}

type Window = (f64, Option<DateTime<Utc>>);

impl ProviderUsage {
    fn from_windows(session: Option<Window>, weekly: Option<Window>) -> Result<Self, String> {
        if session.is_none() && weekly.is_none() {
            return Err("No valid usage windows".into());
        }
        let (session_pct, session_resets_at) = session.unwrap_or_default();
        let (weekly_pct, weekly_resets_at) = weekly.unwrap_or_default();
        Ok(Self {
            session_pct,
            session_resets_at,
            weekly_pct,
            weekly_resets_at,
            session_available: session.is_some(),
            weekly_available: weekly.is_some(),
        })
    }
}

impl Default for ProviderUsage {
    fn default() -> Self {
        Self {
            session_pct: 0.0,
            session_resets_at: None,
            weekly_pct: 0.0,
            weekly_resets_at: None,
            session_available: true,
            weekly_available: true,
        }
    }
}

#[derive(Clone)]
pub struct UsageInfo {
    pub claude: ProviderUsage,
    /// Claude のトークンが見つかり使用率取得が可能かどうか
    pub claude_configured: bool,
    pub codex: ProviderUsage,
    /// Codex のトークンが見つかり使用率取得が可能かどうか
    pub codex_configured: bool,
}

/// 外部ツール(AI等)向けの状態ファイルJSON
#[derive(Serialize)]
struct StatusFile<'a> {
    /// このファイルが書かれた時刻 (RFC3339, ローカルTZ付き)
    updated_at: String,
    /// スキーマバージョン。フォーマット変更時にインクリメント
    schema_version: u32,
    /// LimitChecker 自身のバージョン
    app_version: &'static str,
    claude_configured: bool,
    claude: &'a ProviderUsage,
    codex_configured: bool,
    codex: &'a ProviderUsage,
}

impl Default for UsageInfo {
    fn default() -> Self {
        Self {
            claude: ProviderUsage::default(),
            // 初回ポーリング完了までは両方表示を維持する
            claude_configured: true,
            codex: ProviderUsage::default(),
            codex_configured: true,
        }
    }
}

static EXTRA_ROOTS: OnceLock<Vec<reqwest::Certificate>> = OnceLock::new();

fn write_log(message: &str) {
    static ERROR_REPORTED: AtomicBool = AtomicBool::new(false);
    if !crate::LOG_ENABLED.load(Ordering::SeqCst) {
        return;
    }

    let result = storage::access(storage::LOG, |path| {
        fs::create_dir_all(path.parent().unwrap())?;
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        file.write_all(format!("[{now}] {message}\n").as_bytes())
    });
    if let Err(error) = result {
        if !ERROR_REPORTED.swap(true, Ordering::SeqCst) {
            crate::report_background_storage_error(error);
        }
    } else {
        ERROR_REPORTED.store(false, Ordering::SeqCst);
    }
}

pub fn configure_custom_ca() -> Result<(), String> {
    let Some(file) = env::var_os("LIMITCHECKER_CA_BUNDLE") else {
        return Ok(());
    };
    let path = storage::external_path(file.into())
        .map_err(|err| format!("LIMITCHECKER_CA_BUNDLE: {err}"))?;
    let pem = fs::read(&path).map_err(|err| format!("{}\n{err}", path.display()))?;
    let roots = reqwest::Certificate::from_pem_bundle(&pem)
        .map_err(|err| format!("{}\n{err}", path.display()))?;
    if roots.is_empty() {
        return Err(format!("{}\nNo PEM certificates found", path.display()));
    }
    EXTRA_ROOTS.set(roots).ok();
    Ok(())
}

fn build_client() -> reqwest::Result<reqwest::blocking::Client> {
    let mut builder = reqwest::blocking::Client::builder().timeout(Duration::from_secs(30));
    if let Some(roots) = EXTRA_ROOTS.get() {
        for root in roots {
            builder = builder.add_root_certificate(root.clone());
        }
    }
    builder.build()
}

fn limitchecker_user_agent() -> String {
    format!("LimitChecker/{}", env!("CARGO_PKG_VERSION"))
}

pub fn poll_once(info: &mut UsageInfo) -> String {
    match build_client() {
        Ok(client) => refresh_usage(&client, info),
        Err(error) => write_log(&format!("HTTP client initialization failed: {error}")),
    }
    publish_status(info)
}

fn refresh_usage(client: &reqwest::blocking::Client, info: &mut UsageInfo) {
    let claude_auth = credentials::read_claude_auth();
    info.claude_configured = matches!(claude_auth, Some(credentials::ClaudeAuth::BearerToken(_)));
    match claude_auth {
        Some(credentials::ClaudeAuth::BearerToken(token)) => {
            match fetch_claude_usage(client, &token) {
                Ok(usage) => info.claude = usage,
                Err(error) => write_log(&format!("Claude usage failed: {error}")),
            }
        }
        Some(credentials::ClaudeAuth::Unsupported(reason)) => {
            write_log(&format!("Claude usage skipped: {reason}"))
        }
        None => write_log("Claude usage skipped: no valid token found"),
    }

    let codex_token = credentials::read_codex_token();
    info.codex_configured = codex_token.is_some();
    match codex_token {
        Some(token) => match fetch_codex_usage(client, &token) {
            Ok(usage) => info.codex = usage,
            Err(error) => write_log(&format!("Codex usage failed: {error}")),
        },
        None => write_log("Codex usage skipped: no valid token found"),
    }
}

/// --once の標準出力とファイルで同じ更新時刻・内容を使う。
fn publish_status(info: &UsageInfo) -> String {
    let status = StatusFile {
        updated_at: chrono::Local::now().to_rfc3339(),
        schema_version: 2,
        app_version: env!("CARGO_PKG_VERSION"),
        claude_configured: info.claude_configured,
        claude: &info.claude,
        codex_configured: info.codex_configured,
        codex: &info.codex,
    };
    let json = serde_json::to_string_pretty(&status).expect("status is serializable");
    write_status_file(&json);
    json
}

fn status_lock() -> Result<storage::NamedLock, String> {
    storage::NamedLock::acquire(r"Local\LimitChecker.Status", 5000)
        .map_err(|e| format!("status.json: {e}"))
}

fn write_status_file(json: &str) {
    static ERROR_REPORTED: AtomicBool = AtomicBool::new(false);
    if !crate::STATUS_JSON_ENABLED.load(Ordering::SeqCst) {
        return;
    }

    let result = (|| {
        let _lock = status_lock()?;
        // --once の通信中に常駐側が出力を OFF にした場合も再作成しない。
        if !settings::load()?.status_json_enabled {
            return Ok(());
        }
        storage::access(storage::STATUS, |path| {
            storage::write_json(path, json.as_bytes())
        })?;
        write_log("status.json written");
        Ok(())
    })();
    if let Err(error) = result {
        if !ERROR_REPORTED.swap(true, Ordering::SeqCst) {
            crate::report_background_storage_error(error);
        }
    } else {
        ERROR_REPORTED.store(false, Ordering::SeqCst);
    }
}

pub fn set_status_output(enabled: bool) -> Result<(), String> {
    crate::STATUS_JSON_ENABLED.store(enabled, Ordering::SeqCst);
    if enabled {
        return Ok(());
    }
    let _lock = status_lock()?;
    storage::access(storage::STATUS, |path| match fs::remove_file(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    })
}

fn fetch_claude_usage(
    client: &reqwest::blocking::Client,
    token: &str,
) -> Result<ProviderUsage, String> {
    fetch_claude_oauth_usage(client, token).or_else(|e| {
        write_log(&format!(
            "Claude OAuth usage API failed, falling back to Messages API: {}",
            e
        ));
        fetch_claude_messages_usage(client, token)
    })
}

fn fetch_claude_oauth_usage(
    client: &reqwest::blocking::Client,
    token: &str,
) -> Result<ProviderUsage, String> {
    write_log("Claude OAuth usage fetch started");
    let resp = client
        .get("https://api.anthropic.com/api/oauth/usage")
        .header("Authorization", format!("Bearer {}", token))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("accept", "application/json")
        .header("user-agent", limitchecker_user_agent())
        .send()
        .map_err(|e| format!("OAuth usage API request failed: {}", e))?;

    let status = resp.status();
    write_log(&format!("Claude OAuth usage API status: {}", status));

    if !status.is_success() {
        return Err(format!("OAuth usage API HTTP {}", status));
    }

    let usage = resp
        .json::<serde_json::Value>()
        .map_err(|e| format!("OAuth usage API JSON parse failed: {}", e))?;

    let parsed = parse_claude_oauth_usage(&usage)?;
    write_log(&format!(
        "Claude OAuth usage fetched: 5h={:.1}%, weekly={:.1}%",
        parsed.session_pct, parsed.weekly_pct
    ));

    Ok(parsed)
}

fn parse_claude_oauth_usage(usage: &serde_json::Value) -> Result<ProviderUsage, String> {
    let window = |name: &str| {
        let value = usage.get(name)?;
        let pct = percent(value, &["utilization", "used_percent", "percent"])?;
        let reset = ["resets_at", "reset_at", "resetAt"].iter().find_map(|key| {
            let ts = value.get(key)?;
            if let Some(secs) = ts.as_i64() {
                DateTime::from_timestamp(secs, 0)
            } else {
                parse_timestamp(ts.as_str()?)
            }
        });
        Some((pct, reset))
    };
    let weekly = window("seven_day").or_else(|| {
        [
            "seven_day_opus",
            "seven_day_sonnet",
            "seven_day_haiku",
            "seven_day_oauth_apps",
        ]
        .into_iter()
        .filter_map(window)
        .max_by(|a, b| a.0.total_cmp(&b.0))
    });
    ProviderUsage::from_windows(window("five_hour"), weekly)
}

fn percent(value: &serde_json::Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| {
        value
            .get(key)?
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)
    })
}

fn fetch_claude_messages_usage(
    client: &reqwest::blocking::Client,
    token: &str,
) -> Result<ProviderUsage, String> {
    write_log("Claude Messages usage fetch started");
    let body = serde_json::json!({
        "model": "claude-haiku-4-5-20251001",
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "."}]
    });

    let resp = client
        .post("https://api.anthropic.com/v1/messages")
        .header("Authorization", format!("Bearer {}", token))
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .map_err(|e| format!("Messages API request failed: {}", e))?;

    let status = resp.status();
    write_log(&format!("Claude Messages API status: {}", status));

    if !status.is_success() && status.as_u16() != 429 {
        return Err(format!("Claude Messages API HTTP {}", status));
    }

    parse_claude_headers(resp.headers(), status.as_u16())
}

fn parse_claude_headers(
    headers: &reqwest::header::HeaderMap,
    status: u16,
) -> Result<ProviderUsage, String> {
    let window = |utilization_key, status_key, reset_key| {
        let pct = unified_utilization_pct(headers, utilization_key, status_key)
            .or((status == 429).then_some(100.0))?;
        let reset = timestamp_header(headers, reset_key)
            .or_else(|| timestamp_header(headers, "anthropic-ratelimit-unified-reset"));
        Some((pct, reset))
    };
    ProviderUsage::from_windows(
        window(
            "anthropic-ratelimit-unified-5h-utilization",
            "anthropic-ratelimit-unified-5h-status",
            "anthropic-ratelimit-unified-5h-reset",
        ),
        window(
            "anthropic-ratelimit-unified-7d-utilization",
            "anthropic-ratelimit-unified-7d-status",
            "anthropic-ratelimit-unified-7d-reset",
        ),
    )
}

fn fetch_codex_usage(
    client: &reqwest::blocking::Client,
    token: &str,
) -> Result<ProviderUsage, String> {
    write_log("Codex usage fetch started");
    let resp = client
        .get("https://chatgpt.com/backend-api/wham/usage")
        .header("Authorization", format!("Bearer {}", token))
        .header("accept", "application/json")
        .header("user-agent", limitchecker_user_agent())
        .send()
        .map_err(|e| format!("Codex usage API request failed: {}", e))?;

    let status = resp.status();
    write_log(&format!("Codex usage API status: {}", status));

    if !status.is_success() {
        return Err(format!("Codex usage API HTTP {}", status));
    }

    let usage = resp
        .json::<serde_json::Value>()
        .map_err(|e| format!("Codex usage API JSON parse failed: {}", e))?;

    let parsed = parse_codex_usage(&usage)?;
    write_log(&format!(
        "Codex usage fetched: 5h={:.1}%, weekly={:.1}%",
        parsed.session_pct, parsed.weekly_pct
    ));

    Ok(parsed)
}

const CODEX_FIVE_HOUR_SECONDS: i64 = 5 * 60 * 60;
const CODEX_WEEKLY_SECONDS: i64 = 7 * 24 * 60 * 60;

/// Codexの窓は、特別措置中にprimary/secondaryの割り当てが変わる。
/// フィールド名ではなく実際の窓長で5時間/週間を判定し、旧形式にもフォールバックする。
fn parse_codex_usage(usage: &serde_json::Value) -> Result<ProviderUsage, String> {
    let windows = [
        usage.pointer("/rate_limit/primary_window"),
        usage.pointer("/rate_limit/secondary_window"),
    ];
    let legacy = !windows
        .iter()
        .flatten()
        .any(|w| w.get("limit_window_seconds").is_some_and(|v| !v.is_null()));
    let mut session = None;
    let mut weekly = None;
    for (index, window) in windows.into_iter().enumerate() {
        let Some(value) = window else { continue };
        let Some(pct) = percent(value, &["used_percent", "usedPercent"]) else {
            continue;
        };
        let seconds = if legacy {
            [CODEX_FIVE_HOUR_SECONDS, CODEX_WEEKLY_SECONDS][index]
        } else {
            let Some(seconds) = value.get("limit_window_seconds").and_then(|v| v.as_f64()) else {
                continue;
            };
            seconds.round() as i64
        };
        let slot = match seconds {
            CODEX_FIVE_HOUR_SECONDS => &mut session,
            CODEX_WEEKLY_SECONDS => &mut weekly,
            _ => continue,
        };
        slot.get_or_insert_with(|| (pct, parse_codex_reset(value)));
    }
    ProviderUsage::from_windows(session, weekly)
}

fn unified_utilization_pct(
    headers: &reqwest::header::HeaderMap,
    utilization_key: &str,
    status_key: &str,
) -> Option<f64> {
    if let Some(v) = headers
        .get(utilization_key)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_unified_utilization_pct)
    {
        return Some(v);
    }

    if is_exhausted_status(headers, status_key)
        || is_exhausted_status(headers, "anthropic-ratelimit-unified-status")
    {
        return Some(100.0);
    }

    None
}

fn parse_unified_utilization_pct(raw: &str) -> Option<f64> {
    let pct = raw.trim().parse::<f64>().ok()? * 100.0;
    (pct.is_finite() && pct >= 0.0).then_some(pct)
}

fn is_exhausted_status(headers: &reqwest::header::HeaderMap, key: &str) -> bool {
    headers
        .get(key)
        .and_then(|v| v.to_str().ok())
        .map(|v| matches!(v.trim(), "rate_limited" | "exceeded" | "rejected"))
        .unwrap_or(false)
}

fn timestamp_header(headers: &reqwest::header::HeaderMap, key: &str) -> Option<DateTime<Utc>> {
    headers
        .get(key)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_timestamp)
}

fn parse_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let value = raw.trim();
    if let Ok(ts) = value.parse::<i64>() {
        return DateTime::from_timestamp(ts, 0);
    }

    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn parse_codex_reset(window: &serde_json::Value) -> Option<DateTime<Utc>> {
    window
        .get("reset_at")
        .and_then(|v| DateTime::from_timestamp(v.as_i64()?, 0))
        .or_else(|| {
            let seconds = window.get("reset_after_seconds")?.as_i64()?;
            Utc::now().checked_add_signed(chrono::Duration::try_seconds(seconds)?)
        })
}

pub fn format_reset_local(reset: &DateTime<Utc>) -> String {
    use chrono::Local;
    let local = reset.with_timezone(&Local);
    let offset = local.offset();
    let total_secs = offset.local_minus_utc();
    let hours = total_secs / 3600;
    let mins = (total_secs.abs() % 3600) / 60;
    let utc_str = if mins == 0 {
        format!("UTC{:+}", hours)
    } else {
        format!("UTC{:+}:{:02}", hours, mins)
    };
    format!("{} ({})", local.format("%m/%d %H:%M"), utc_str)
}

pub fn format_reset_countdown(reset: &DateTime<Utc>) -> String {
    let now = Utc::now();
    let diff = *reset - now;

    if diff.num_seconds() <= 0 {
        return "now".to_string();
    }

    let days = diff.num_days();
    let hours = diff.num_hours() % 24;
    let mins = diff.num_minutes() % 60;

    if days > 0 {
        format!("{}d {}h {}m", days, hours, mins)
    } else if hours > 0 {
        format!("{}h {}m", hours, mins)
    } else {
        format!("{}m", mins)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue};

    #[test]
    fn published_json_matches_file_and_obeys_a_concurrent_disable() {
        let status = storage::access(storage::STATUS, |path| {
            fs::create_dir(path.parent().unwrap())?;
            Ok(path.to_path_buf())
        })
        .unwrap();
        let mut info = UsageInfo::default();
        let first = publish_status(&info);
        assert_eq!(fs::read_to_string(&status).unwrap(), first);
        info.codex.session_pct = 23.0;
        let updated = publish_status(&info);
        assert_ne!(first, updated);
        assert_eq!(fs::read_to_string(&status).unwrap(), updated);

        settings::save(&settings::Settings {
            status_json_enabled: false,
            ..settings::Settings::default()
        })
        .unwrap();
        set_status_output(false).unwrap();
        // 通信開始時点で ON だった別プロセスを模擬する。
        set_status_output(true).unwrap();
        let stdout = publish_status(&info);
        let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(json["codex"]["session_pct"], 23.0);
        assert!(!status.exists());
        fs::remove_file(status.with_file_name(storage::SETTINGS)).unwrap();
        fs::remove_dir(status.parent().unwrap()).unwrap();
    }

    #[test]
    fn parses_unified_utilization_as_ratio_even_above_one() {
        assert_eq!(parse_unified_utilization_pct("0.42"), Some(42.0));
        assert_eq!(parse_unified_utilization_pct("1.02"), Some(102.0));
    }

    #[test]
    fn exhausted_status_falls_back_to_full_usage() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "anthropic-ratelimit-unified-5h-status",
            HeaderValue::from_static("rate_limited"),
        );

        assert_eq!(
            unified_utilization_pct(
                &headers,
                "anthropic-ratelimit-unified-5h-utilization",
                "anthropic-ratelimit-unified-5h-status",
            ),
            Some(100.0)
        );
    }

    #[test]
    fn missing_unified_headers_on_429_are_treated_as_full_usage() {
        let headers = HeaderMap::new();
        let usage = parse_claude_headers(&headers, 429).unwrap();
        assert_eq!(usage.session_pct, 100.0);
        assert_eq!(usage.weekly_pct, 100.0);
        assert!(parse_claude_headers(&headers, 200).is_err());
        assert_eq!(parse_unified_utilization_pct("1e307"), None);
    }

    #[test]
    fn parses_epoch_and_rfc3339_timestamps() {
        assert!(parse_timestamp("1765944000").is_some());
        assert!(parse_timestamp("2026-04-28T12:34:56Z").is_some());
    }

    #[test]
    fn parses_claude_oauth_usage_windows() {
        let usage = serde_json::json!({
            "five_hour": {
                "utilization": 17.5,
                "resets_at": "2026-04-28T12:34:56Z"
            },
            "seven_day": {
                "utilization": 42.25,
                "resets_at": 1765944000
            }
        });

        let parsed = parse_claude_oauth_usage(&usage).unwrap();

        assert_eq!(parsed.session_pct, 17.5);
        assert!(parsed.session_resets_at.is_some());
        assert_eq!(parsed.weekly_pct, 42.25);
        assert!(parsed.weekly_resets_at.is_some());
    }

    #[test]
    fn picks_largest_split_weekly_claude_oauth_window() {
        let usage = serde_json::json!({
            "five_hour": { "utilization": 1.0 },
            "seven_day": null,
            "seven_day_opus": { "utilization": 55.0, "resets_at": "2026-04-28T12:34:56Z" },
            "seven_day_sonnet": { "utilization": 72.0, "resets_at": "2026-04-29T12:34:56Z" }
        });

        let parsed = parse_claude_oauth_usage(&usage).unwrap();

        assert_eq!(parsed.weekly_pct, 72.0);
    }

    #[test]
    fn invalid_oauth_usage_triggers_fallback_but_zero_is_valid() {
        let missing = serde_json::json!({"five_hour": null, "seven_day": {"utilization":"?"}});
        assert!(parse_claude_oauth_usage(&missing).is_err());
        let usage = serde_json::json!({"seven_day": {"utilization":0}, "seven_day_opus":{"utilization":95}});
        let parsed = parse_claude_oauth_usage(&usage).unwrap();
        assert!(!parsed.session_available);
        assert!(parsed.weekly_available);
        assert_eq!(parsed.weekly_pct, 0.0);
    }

    #[test]
    fn codex_distinguishes_null_legacy_windows_and_invalid_resets() {
        let mut usage = serde_json::json!({"rate_limit": {
            "primary_window": null,
            "secondary_window": {"usedPercent":0, "reset_after_seconds":i64::MAX}
        }});
        let parsed = parse_codex_usage(&usage).unwrap();
        assert!(!parsed.session_available);
        assert!(parsed.weekly_available);
        assert!(parsed.weekly_resets_at.is_none());
        usage["rate_limit"]["secondary_window"] = serde_json::Value::Null;
        assert!(parse_codex_usage(&usage).is_err());
    }

    #[test]
    fn codex_maps_reversed_windows_by_duration() {
        let usage = serde_json::json!({"rate_limit": {
            "primary_window":{"limit_window_seconds":604800,"used_percent":93},
            "secondary_window":{"limit_window_seconds":18000,"used_percent":3}
        }});
        let parsed = parse_codex_usage(&usage).unwrap();
        assert_eq!((parsed.session_pct, parsed.weekly_pct), (3.0, 93.0));
    }

    #[test]
    fn maps_special_codex_response_to_weekly_only() {
        let usage = serde_json::json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 28.0,
                    "limit_window_seconds": 604800,
                    "reset_at": 1784512825
                },
                "secondary_window": null
            }
        });

        let parsed = parse_codex_usage(&usage).unwrap();

        assert!(!parsed.session_available);
        assert_eq!(parsed.session_pct, 0.0);
        assert!(parsed.session_resets_at.is_none());
        assert!(parsed.weekly_available);
        assert_eq!(parsed.weekly_pct, 28.0);
        assert!(parsed.weekly_resets_at.is_some());
    }

    #[test]
    fn maps_legacy_codex_response_to_five_hour_and_weekly() {
        let usage = serde_json::json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 12.0,
                    "limit_window_seconds": 18000,
                    "reset_at": 1784512825
                },
                "secondary_window": {
                    "used_percent": 34.0,
                    "limit_window_seconds": 604800,
                    "reset_at": 1784944825
                }
            }
        });

        let parsed = parse_codex_usage(&usage).unwrap();

        assert!(parsed.session_available);
        assert_eq!(parsed.session_pct, 12.0);
        assert!(parsed.weekly_available);
        assert_eq!(parsed.weekly_pct, 34.0);
    }
}
