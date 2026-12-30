use std::error::Error as StdError;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::credentials::{read_credentials, redact, Credentials, CredentialsError};
use crate::paths::Env;
use crate::types::{format_iso_ms, parse_iso_ms, Report, ReportLimit, ReportLimits, ROUNDING};

pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub const FUTURE_SLACK_MS: i64 = 60_000;

const TIMEOUT_MS: u64 = 5_000;
const SAME_WINDOW_MS: i64 = 30 * 60_000;
const WARNING_FLOOR_PERCENT: f64 = 70.0;
const EXHAUSTED_PERCENT: f64 = 100.0;

pub(crate) const SESSION_WINDOW_SECONDS: u64 = 18_000;
pub(crate) const WEEKLY_WINDOW_SECONDS: u64 = 604_800;

const SESSION_PACE: [(f64, f64); 1] = [(90.0, 0.72)];
const WEEKLY_PACE: [(f64, f64); 3] = [(75.0, 0.6), (50.0, 0.35), (25.0, 0.15)];

const PAYLOAD_KEYS: [&str; 8] = [
    "five_hour",
    "seven_day",
    "seven_day_oauth_apps",
    "seven_day_opus",
    "seven_day_sonnet",
    "cinder_cove",
    "extra_usage",
    "limits",
];

struct LimitSpec {
    key: &'static str,
    label: &'static str,
    top_level: Option<&'static str>,
    kind: &'static str,
    model: Option<&'static str>,
    window_seconds: u64,
}

const LIMIT_SPECS: [LimitSpec; 3] = [
    LimitSpec {
        key: "session",
        label: "Current session",
        top_level: Some("five_hour"),
        kind: "session",
        model: None,
        window_seconds: SESSION_WINDOW_SECONDS,
    },
    LimitSpec {
        key: "weekly",
        label: "Current week (all models)",
        top_level: Some("seven_day"),
        kind: "weekly_all",
        model: None,
        window_seconds: WEEKLY_WINDOW_SECONDS,
    },
    LimitSpec {
        key: "fable",
        label: "Current week (Fable)",
        top_level: None,
        kind: "weekly_scoped",
        model: Some("fable"),
        window_seconds: WEEKLY_WINDOW_SECONDS,
    },
];

#[derive(Clone, Debug, PartialEq)]
pub struct UsageError {
    pub code: &'static str,
    pub message: String,
    pub status: Option<u16>,
    pub retry_after_seconds: Option<f64>,
}

impl fmt::Display for UsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl StdError for UsageError {}

impl From<CredentialsError> for UsageError {
    fn from(err: CredentialsError) -> Self {
        Self {
            code: err.code,
            message: err.message,
            status: None,
            retry_after_seconds: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LimitState {
    Unknown,
    Normal,
    Warning,
    Critical,
    Exhausted,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitReading {
    pub key: String,
    pub label: String,
    pub percent: Option<f64>,
    pub state: LimitState,
    pub dormant: bool,
    pub is_active: bool,
    pub resets_at: Option<String>,
    pub resets_in_seconds: Option<i64>,
    pub window_seconds: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanInfo {
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowThreshold {
    pub window_seconds: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowThresholds {
    pub session: WindowThreshold,
    pub weekly: WindowThreshold,
    pub fable: WindowThreshold,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedThresholds {
    pub warning_floor_percent: f64,
    pub exhausted_percent: f64,
    pub critical_percent: f64,
    pub windows: WindowThresholds,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtraUsage {
    pub enabled: bool,
    pub disabled_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Quota {
    pub fetched_at: String,
    pub plan: PlanInfo,
    pub limits: Vec<LimitReading>,
    pub thresholds: ResolvedThresholds,
    pub extra_usage: ExtraUsage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,
}

pub fn seconds_until(iso: Option<&str>, now_ms: i64) -> Option<i64> {
    let reset_ms = iso.and_then(parse_iso_ms)?;
    if reset_ms <= now_ms {
        return Some(0);
    }
    Some((reset_ms.saturating_sub(now_ms).saturating_add(500)) / 1_000)
}

pub fn normalize(raw: Option<&Value>, plan: PlanInfo, include_raw: bool, now_ms: i64) -> Quota {
    let entries = raw
        .and_then(|r| r.get("limits"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let limits = LIMIT_SPECS
        .iter()
        .map(|spec| build_limit(spec, raw, entries, plan.rate_limit_tier.as_deref(), now_ms))
        .collect();

    let extra = raw.and_then(|r| r.get("extra_usage"));
    let thresholds = resolve_thresholds(plan.rate_limit_tier.as_deref());

    Quota {
        fetched_at: format_iso_ms(now_ms),
        plan,
        limits,
        thresholds,
        extra_usage: ExtraUsage {
            enabled: extra
                .and_then(|e| e.get("is_enabled"))
                .and_then(Value::as_bool)
                == Some(true),
            disabled_reason: extra
                .and_then(|e| e.get("disabled_reason"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        raw: include_raw.then(|| raw.cloned().unwrap_or(Value::Null)),
    }
}

pub fn empty_quota(include_raw: bool, now_ms: i64) -> Quota {
    normalize(None, PlanInfo::default(), include_raw, now_ms)
}

pub fn with_report(quota: Option<&Quota>, report: &Report, now_ms: i64) -> Quota {
    let base = quota.cloned().unwrap_or_else(|| empty_quota(false, now_ms));
    let base_at = snapshot_at(quota, now_ms);
    let report_is_newer = base_at.is_none_or(|b| report.at >= b);
    let rate_tier = base.plan.rate_limit_tier.as_deref();

    let limits = base
        .limits
        .iter()
        .map(|limit| merge_report_limit(limit, report, report_is_newer, rate_tier, now_ms))
        .collect();

    let fetched = if quota.is_some() {
        base_at.map_or(report.at, |b| b.max(report.at))
    } else {
        report.at
    };

    Quota {
        fetched_at: format_iso_ms(fetched),
        limits,
        ..base
    }
}

pub fn report_conflicts(quota: Option<&Quota>, report: &Report, now_ms: i64) -> bool {
    let Some(quota) = quota else {
        return false;
    };
    quota.limits.iter().any(|limit| {
        let Some(r) = report_limit_for(&report.limits, &limit.key) else {
            return false;
        };
        if r.fell == Some(true)
            || !r.percent.is_finite()
            || is_expired(r.resets_at.as_deref(), now_ms)
        {
            return false;
        }
        let Some(limit_pct) = limit.percent.filter(|p| p.is_finite()) else {
            return false;
        };
        let ours = limit.resets_at.as_deref().and_then(parse_iso_ms);
        let theirs = r.resets_at.as_deref().and_then(parse_iso_ms);
        let same = match (ours, theirs) {
            (Some(o), Some(t)) => (o - t).abs() <= SAME_WINDOW_MS,
            _ => true,
        };
        same && limit_pct - r.percent >= ROUNDING
    })
}

pub fn with_held(quota: &Quota, held: Option<&Quota>, now_ms: i64) -> Quota {
    let Some(held) = held else {
        return quota.clone();
    };
    let rate_tier = quota.plan.rate_limit_tier.as_deref();

    let limits = quota
        .limits
        .iter()
        .map(|limit| merge_held_limit(limit, held, rate_tier, now_ms))
        .collect();

    Quota {
        limits,
        ..quota.clone()
    }
}

pub async fn fetch_usage(
    client: &reqwest::Client,
    url: &str,
    creds: &Credentials,
) -> Result<Value, UsageError> {
    let res = client
        .get(url)
        .header("authorization", format!("Bearer {}", creds.access_token))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("content-type", "application/json")
        .timeout(Duration::from_millis(TIMEOUT_MS))
        .send()
        .await
        .map_err(|err| {
            let msg = if err.is_timeout() {
                format!("Request timed out after {TIMEOUT_MS}ms.")
            } else {
                network_message(&err)
            };
            UsageError {
                code: "ENET",
                message: msg,
                status: None,
                retry_after_seconds: None,
            }
        })?;

    let status = res.status().as_u16();
    let is_success = res.status().is_success();
    let retry_after = parse_retry_after(res.headers());

    let body = res.text().await.map_err(|err| {
        let msg = if err.is_timeout() {
            format!("Response body stalled and timed out after {TIMEOUT_MS}ms.")
        } else {
            network_message(&err)
        };
        UsageError {
            code: "ENET",
            message: msg,
            status: None,
            retry_after_seconds: None,
        }
    })?;

    let json: Option<Value> = serde_json::from_str(&body).ok();

    if json
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        == Some("rate_limit_error")
    {
        return Err(UsageError {
            code: "ERATE",
            message: "Usage endpoint is rate limited.".to_string(),
            status: Some(status),
            retry_after_seconds: retry_after,
        });
    }
    if status == 401 {
        return Err(UsageError {
            code: "EAUTH",
            message: format!(
                "Access token {} was rejected. Run any Claude Code command to refresh it.",
                redact(&creds.access_token)
            ),
            status: Some(401),
            retry_after_seconds: None,
        });
    }
    if status == 429 {
        return Err(UsageError {
            code: "ERATE",
            message: "Usage endpoint is rate limited.".to_string(),
            status: Some(429),
            retry_after_seconds: retry_after,
        });
    }
    if !is_success {
        return Err(UsageError {
            code: "EAPI",
            message: format!("Usage endpoint returned HTTP {status}."),
            status: Some(status),
            retry_after_seconds: None,
        });
    }
    let Some(valid_json) = json.filter(is_usage_payload) else {
        return Err(UsageError {
            code: "EAPI",
            message: "Usage endpoint returned a body with no usage fields.".to_string(),
            status: Some(status),
            retry_after_seconds: None,
        });
    };
    Ok(valid_json)
}

pub async fn get_quota(client: &reqwest::Client, env: &Env) -> Result<Quota, UsageError> {
    let creds = read_credentials(env)?;
    let raw = fetch_usage(client, USAGE_URL, &creds).await?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    Ok(normalize(
        Some(&raw),
        PlanInfo {
            subscription_type: creds.subscription_type,
            rate_limit_tier: creds.rate_limit_tier,
        },
        env.ccquota_raw,
        now_ms,
    ))
}

fn build_limit(
    spec: &LimitSpec,
    raw: Option<&Value>,
    entries: &[Value],
    rate_limit_tier: Option<&str>,
    now_ms: i64,
) -> LimitReading {
    let entry = entries.iter().find(|l| {
        l.get("kind").and_then(Value::as_str) == Some(spec.kind)
            && spec.model.is_none_or(|want| {
                l.get("scope")
                    .and_then(|s| s.get("model"))
                    .and_then(|m| m.get("display_name"))
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.to_lowercase() == want)
            })
    });
    let top = spec.top_level.and_then(|k| raw.and_then(|r| r.get(k)));

    let percent = finite_f64(top.and_then(|t| t.get("utilization")))
        .or_else(|| finite_f64(entry.and_then(|e| e.get("percent"))));
    let resets_at = top
        .and_then(|t| t.get("resets_at"))
        .and_then(Value::as_str)
        .or_else(|| {
            entry
                .and_then(|e| e.get("resets_at"))
                .and_then(Value::as_str)
        })
        .map(str::to_owned);
    let is_active = entry
        .and_then(|e| e.get("is_active"))
        .and_then(Value::as_bool)
        == Some(true);
    let dormant = percent.is_some() && resets_at.is_none() && !is_active;
    let state = compute_state(
        spec.key,
        percent,
        resets_at.as_deref(),
        rate_limit_tier,
        now_ms,
    );

    LimitReading {
        key: spec.key.to_string(),
        label: spec.label.to_string(),
        percent,
        state,
        dormant,
        is_active,
        resets_in_seconds: seconds_until(resets_at.as_deref(), now_ms),
        resets_at,
        window_seconds: spec.window_seconds,
    }
}

fn merge_report_limit(
    limit: &LimitReading,
    report: &Report,
    report_is_newer: bool,
    rate_limit_tier: Option<&str>,
    now_ms: i64,
) -> LimitReading {
    let Some(r) = report_limit_for(&report.limits, &limit.key) else {
        return limit.clone();
    };
    if !r.percent.is_finite() || is_expired(r.resets_at.as_deref(), now_ms) {
        return limit.clone();
    }

    let mut percent = r.percent;
    let mut resets_at = r.resets_at.clone().or_else(|| limit.resets_at.clone());

    if let Some(limit_pct) = limit.percent.filter(|p| p.is_finite()) {
        let ours = limit.resets_at.as_deref().and_then(parse_iso_ms);
        let theirs = r.resets_at.as_deref().and_then(parse_iso_ms);
        match (ours, theirs) {
            (Some(o), Some(t)) if o - t > SAME_WINDOW_MS => return limit.clone(),
            (Some(o), Some(t)) if (o - t).abs() > SAME_WINDOW_MS => {}
            _ => {
                if limit_pct - r.percent >= ROUNDING && r.fell != Some(true) {
                    return limit.clone();
                }
                percent = if report_is_newer {
                    settle(r.percent, limit_pct)
                } else {
                    settle(limit_pct, r.percent)
                };
                resets_at = limit.resets_at.clone().or_else(|| r.resets_at.clone());
            }
        }
    }

    LimitReading {
        key: limit.key.clone(),
        label: limit.label.clone(),
        percent: Some(percent),
        state: compute_state(
            &limit.key,
            Some(percent),
            resets_at.as_deref(),
            rate_limit_tier,
            now_ms,
        ),
        dormant: resets_at.is_none() && !limit.is_active,
        is_active: limit.is_active,
        resets_in_seconds: seconds_until(resets_at.as_deref(), now_ms),
        resets_at,
        window_seconds: limit.window_seconds,
    }
}

fn merge_held_limit(
    limit: &LimitReading,
    held: &Quota,
    rate_limit_tier: Option<&str>,
    now_ms: i64,
) -> LimitReading {
    if !matches!(limit.key.as_str(), "session" | "weekly") {
        return limit.clone();
    }
    let Some(h) = held.limits.iter().find(|l| l.key == limit.key) else {
        return limit.clone();
    };
    let (Some(limit_pct), Some(held_pct)) = (
        limit.percent.filter(|p| p.is_finite()),
        h.percent.filter(|p| p.is_finite()),
    ) else {
        return limit.clone();
    };
    let (Some(ours), Some(theirs)) = (
        limit.resets_at.as_deref().and_then(parse_iso_ms),
        h.resets_at.as_deref().and_then(parse_iso_ms),
    ) else {
        return limit.clone();
    };
    if ours - theirs > SAME_WINDOW_MS || theirs <= now_ms {
        return limit.clone();
    }

    let later = theirs - ours > SAME_WINDOW_MS;
    let percent = if later {
        held_pct
    } else {
        settle(limit_pct, held_pct)
    };
    if (percent - limit_pct).abs() == 0.0 && !later {
        return limit.clone();
    }
    let resets_at = if later {
        h.resets_at.clone()
    } else {
        limit.resets_at.clone()
    };

    LimitReading {
        key: limit.key.clone(),
        label: limit.label.clone(),
        percent: Some(percent),
        state: compute_state(
            &limit.key,
            Some(percent),
            resets_at.as_deref(),
            rate_limit_tier,
            now_ms,
        ),
        dormant: false,
        is_active: limit.is_active,
        resets_in_seconds: seconds_until(resets_at.as_deref(), now_ms),
        resets_at,
        window_seconds: limit.window_seconds,
    }
}

pub(crate) fn resolve_thresholds(rate_limit_tier: Option<&str>) -> ResolvedThresholds {
    ResolvedThresholds {
        warning_floor_percent: WARNING_FLOOR_PERCENT,
        exhausted_percent: EXHAUSTED_PERCENT,
        critical_percent: critical_percent_for(rate_limit_tier),
        windows: WindowThresholds {
            session: WindowThreshold {
                window_seconds: SESSION_WINDOW_SECONDS,
            },
            weekly: WindowThreshold {
                window_seconds: WEEKLY_WINDOW_SECONDS,
            },
            fable: WindowThreshold {
                window_seconds: WEEKLY_WINDOW_SECONDS,
            },
        },
    }
}

fn critical_percent_for(rate_limit_tier: Option<&str>) -> f64 {
    match rate_limit_tier {
        Some("default_claude_max_20x") => 99.75,
        Some("default_claude_max_5x") => 99.0,
        _ => 95.0,
    }
}

fn compute_state(
    key: &str,
    percent: Option<f64>,
    resets_at: Option<&str>,
    rate_limit_tier: Option<&str>,
    now_ms: i64,
) -> LimitState {
    let window_seconds = match key {
        "session" => SESSION_WINDOW_SECONDS,
        "weekly" | "fable" | "claude_gpt" => WEEKLY_WINDOW_SECONDS,
        _ => 0,
    };
    compute_state_for_window(
        key,
        window_seconds,
        percent,
        resets_at,
        rate_limit_tier,
        now_ms,
    )
}

pub(crate) fn compute_state_for_window(
    key: &str,
    window_seconds: u64,
    percent: Option<f64>,
    resets_at: Option<&str>,
    rate_limit_tier: Option<&str>,
    now_ms: i64,
) -> LimitState {
    let Some(pct) = percent.filter(|p| p.is_finite()) else {
        return LimitState::Unknown;
    };
    if pct >= EXHAUSTED_PERCENT {
        return LimitState::Exhausted;
    }
    if pct >= critical_percent_for(rate_limit_tier) {
        return LimitState::Critical;
    }
    if pct < WARNING_FLOOR_PERCENT {
        return LimitState::Normal;
    }

    let (eff_window, pace): (u64, &[(f64, f64)]) = if key == "session" {
        (
            if window_seconds > 0 {
                window_seconds
            } else {
                SESSION_WINDOW_SECONDS
            },
            &SESSION_PACE,
        )
    } else if matches!(key, "weekly" | "fable" | "claude_gpt") || window_seconds >= 86_400 {
        (
            if window_seconds > 0 {
                window_seconds
            } else {
                WEEKLY_WINDOW_SECONDS
            },
            &WEEKLY_PACE,
        )
    } else {
        return LimitState::Normal;
    };
    let Some(elapsed) = elapsed_fraction(resets_at, eff_window, now_ms) else {
        return LimitState::Normal;
    };
    let ahead = pace
        .iter()
        .any(|&(threshold_pct, time_pct)| pct >= threshold_pct && elapsed <= time_pct);
    if ahead {
        LimitState::Warning
    } else {
        LimitState::Normal
    }
}

fn elapsed_fraction(resets_at: Option<&str>, window_seconds: u64, now_ms: i64) -> Option<f64> {
    let reset_ms = resets_at.and_then(parse_iso_ms)?;
    let window_ms = (window_seconds as f64) * 1_000.0;
    let start_ms = (reset_ms as f64) - window_ms;
    Some((((now_ms as f64) - start_ms) / window_ms).clamp(0.0, 1.0))
}

fn settle(newer: f64, older: f64) -> f64 {
    if (newer - older).abs() < ROUNDING {
        newer.max(older)
    } else {
        newer
    }
}

fn snapshot_at(quota: Option<&Quota>, now_ms: i64) -> Option<i64> {
    let q = quota?;
    let at = parse_iso_ms(&q.fetched_at).unwrap_or(0);
    (at - now_ms <= FUTURE_SLACK_MS).then_some(at)
}

fn report_limit_for<'a>(limits: &'a ReportLimits, key: &str) -> Option<&'a ReportLimit> {
    match key {
        "session" => limits.session.as_ref(),
        "weekly" => limits.weekly.as_ref(),
        _ => None,
    }
}

fn is_expired(resets_at: Option<&str>, now_ms: i64) -> bool {
    resets_at
        .and_then(parse_iso_ms)
        .is_some_and(|reset_ms| reset_ms <= now_ms)
}

fn finite_f64(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64).filter(|n| n.is_finite())
}

fn is_usage_payload(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|obj| PAYLOAD_KEYS.iter().any(|k| obj.contains_key(*k)))
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if raw.is_empty() {
        return None;
    }
    raw.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n > 0.0)
}

fn network_message(err: &reqwest::Error) -> String {
    let mut chain = Vec::new();
    let mut has_conn_fail = false;

    let mut cur: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            ) {
                has_conn_fail = true;
            }
        }
        chain.push(e.to_string());
        cur = e.source();
    }

    let joined = chain.join(" | ").to_lowercase();
    if is_tls_failure(&joined) {
        return "TLS verification failed — a proxy may be intercepting HTTPS.".to_string();
    }
    if has_conn_fail || joined.contains("connection refused") || joined.contains("connection reset")
    {
        return "Connection to api.anthropic.com failed.".to_string();
    }
    if joined.contains("dns error")
        || joined.contains("lookup address")
        || joined.contains("nodename nor servname")
        || joined.contains("name or service not known")
        || joined.contains("temporary failure in name resolution")
        || joined.contains("no such host")
    {
        return "Cannot resolve api.anthropic.com — offline?".to_string();
    }
    "Network request failed.".to_string()
}

fn is_tls_failure(lower_chain: &str) -> bool {
    lower_chain.contains("certificate")
        || lower_chain.contains("tls")
        || lower_chain.contains("handshake")
        || lower_chain.contains("received fatal alert")
        || lower_chain.contains("corrupt message")
        || lower_chain.contains("invalid peer")
        || lower_chain.contains("unknownissuer")
}
