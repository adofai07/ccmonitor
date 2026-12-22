use serde::{Deserialize, Serialize};

use crate::credentials::Credentials;
use crate::paths::Env;
use crate::types::Report;

#[derive(Clone, Debug)]
pub struct UsageError {
    pub code: &'static str,
    pub message: String,
    pub status: Option<u16>,
    pub retry_after_seconds: Option<f64>,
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

#[derive(Clone, Debug, Serialize, Deserialize)]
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

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanInfo {
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowThreshold {
    pub window_seconds: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WindowThresholds {
    pub session: WindowThreshold,
    pub weekly: WindowThreshold,
    pub fable: WindowThreshold,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedThresholds {
    pub warning_floor_percent: f64,
    pub exhausted_percent: f64,
    pub critical_percent: f64,
    pub windows: WindowThresholds,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtraUsage {
    pub enabled: bool,
    pub disabled_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Quota {
    pub fetched_at: String,
    pub plan: PlanInfo,
    pub limits: Vec<LimitReading>,
    pub thresholds: ResolvedThresholds,
    pub extra_usage: ExtraUsage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<serde_json::Value>,
}

pub fn seconds_until(iso: Option<&str>, now_ms: i64) -> Option<i64> {
    let _ = (iso, now_ms);
    unimplemented!()
}

pub fn normalize(
    raw: Option<&serde_json::Value>,
    plan: PlanInfo,
    include_raw: bool,
    now_ms: i64,
) -> Quota {
    let _ = (raw, plan, include_raw, now_ms);
    unimplemented!()
}

pub fn empty_quota(include_raw: bool, now_ms: i64) -> Quota {
    let _ = (include_raw, now_ms);
    unimplemented!()
}

pub fn with_report(quota: Option<&Quota>, report: &Report, now_ms: i64) -> Quota {
    let _ = (quota, report, now_ms);
    unimplemented!()
}

pub fn report_conflicts(quota: Option<&Quota>, report: &Report, now_ms: i64) -> bool {
    let _ = (quota, report, now_ms);
    unimplemented!()
}

pub fn with_held(quota: &Quota, held: Option<&Quota>, now_ms: i64) -> Quota {
    let _ = (quota, held, now_ms);
    unimplemented!()
}

pub async fn fetch_usage(
    client: &reqwest::Client,
    url: &str,
    creds: &Credentials,
) -> Result<serde_json::Value, UsageError> {
    let _ = (client, url, creds);
    unimplemented!()
}

pub async fn get_quota(client: &reqwest::Client, env: &Env) -> Result<Quota, UsageError> {
    let _ = (client, env);
    unimplemented!()
}
