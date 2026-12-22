use serde::{Deserialize, Serialize};

pub const HISTORY_CAPACITY: usize = 360;
pub const HISTORY_KEPT: usize = 14_400;
pub const HISTORY_KEYS: [&str; 3] = ["session", "weekly", "fable"];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sample {
    pub t: i64,
    pub p: [Option<f64>; 3],
}

#[derive(Clone, Copy, Debug)]
pub struct Point {
    pub t: i64,
    pub p: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FitResult {
    pub key: String,
    pub burn_percent_per_hour: Option<f64>,
    pub se_rate_percent_per_hour: Option<f64>,
    pub projected_at: Option<i64>,
    pub eta_uncertainty_seconds: Option<i64>,
    pub provisional: bool,
    pub since_t: Option<i64>,
    pub sample_count: usize,
    pub span_ms: i64,
    pub delta_percent: f64,
    pub min_sample_count: usize,
}

pub fn run_start(points: &[Point]) -> usize {
    let _ = points;
    unimplemented!()
}

pub fn fit_key(
    samples: &[Sample],
    key: &str,
    resets_at: Option<&str>,
    max_gap_ms: i64,
    now_ms: i64,
) -> FitResult {
    let _ = (samples, key, resets_at, max_gap_ms, now_ms);
    unimplemented!()
}
