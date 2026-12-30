use serde::{Deserialize, Serialize};

use crate::types::{parse_iso_ms, ROUNDING};

pub const HISTORY_CAPACITY: usize = 360;
pub const HISTORY_KEPT: usize = 14_400;
pub const HISTORY_KEYS: [&str; 3] = ["session", "weekly", "fable"];

const HOUR_MS: f64 = 3_600_000.0;
const MIN_SAMPLES: usize = 3;
const RESET_DROP: f64 = ROUNDING;
const QUANT_VAR: f64 = 1.0 / 12.0;
const PARAMS_PER_SEGMENT: f64 = 3.0;
const TIE: f64 = 1e-9;
const ETA_UNCERTAIN_RATIO: f64 = 0.25;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub t: i64,
    pub p: [Option<f64>; 3],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub t: i64,
    pub p: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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

struct PrefixSums {
    at: Vec<f64>,
    t: Vec<f64>,
    p: Vec<f64>,
    tt: Vec<f64>,
    tp: Vec<f64>,
    pp: Vec<f64>,
    hh: Vec<f64>,
}

struct Line {
    n: usize,
    slope: f64,
    rss: f64,
    sxx: f64,
}

#[derive(Clone, Copy)]
struct SlopeFit {
    rate: f64,
    se_rate: f64,
}

pub fn run_start(points: &[Point]) -> usize {
    let n = points.len();
    if n < 2 * MIN_SAMPLES {
        return 0;
    }
    let sums = prefix_sums(points);
    let per_segment = PARAMS_PER_SEGMENT * (n as f64).ln();
    let mut best = vec![f64::INFINITY; n + 1];
    let mut start = vec![0usize; n + 1];
    best[0] = 0.0;

    for j in MIN_SAMPLES..=n {
        let mut low = f64::INFINITY;
        let lead = start[j - 1];
        if j - lead >= MIN_SAMPLES && best[lead].is_finite() {
            try_candidate(
                points,
                &sums,
                per_segment,
                lead,
                j,
                &mut low,
                &mut best,
                &mut start,
            );
        }
        for i in (0..=j - MIN_SAMPLES).rev() {
            if i != lead && best[i].is_finite() {
                try_candidate(
                    points,
                    &sums,
                    per_segment,
                    i,
                    j,
                    &mut low,
                    &mut best,
                    &mut start,
                );
            }
        }
    }
    start[n]
}

pub fn fit_key(
    samples: &[Sample],
    key: &str,
    resets_at: Option<&str>,
    max_gap_ms: i64,
    now_ms: i64,
) -> FitResult {
    match HISTORY_KEYS.iter().position(|&k| k == key) {
        Some(slot_idx) => fit_slot(samples, slot_idx, key, resets_at, max_gap_ms, now_ms),
        None => empty_fit(key),
    }
}

pub fn fit_slot(
    samples: &[Sample],
    slot_idx: usize,
    key: &str,
    resets_at: Option<&str>,
    max_gap_ms: i64,
    now_ms: i64,
) -> FitResult {
    if slot_idx >= 3 {
        return empty_fit(key);
    }
    let raw = raw_series_slot(samples, slot_idx, max_gap_ms);
    let start = run_start(&raw);
    let points = &raw[start..];
    let fit = fit_of(points);
    let projected_at = projection_from_slot(points, fit, resets_at, max_gap_ms, now_ms);

    let remaining = points.last().map(|pt| 100.0 - pt.p);
    let eta_spread_ms = match (fit, remaining) {
        (Some(f), Some(rem)) if f.rate > 0.0 => {
            let spread = (rem / (f.rate * f.rate)) * f.se_rate * HOUR_MS;
            spread.is_finite().then_some(spread)
        }
        _ => None,
    };
    let horizon_ms = projected_at.map(|proj| (proj - now_ms).max(1) as f64);
    let provisional = match (eta_spread_ms, horizon_ms) {
        (Some(spread), Some(horizon)) => spread / horizon > ETA_UNCERTAIN_RATIO,
        _ => false,
    };

    FitResult {
        key: key.to_string(),
        burn_percent_per_hour: fit.map(|f| f.rate),
        se_rate_percent_per_hour: fit.map(|f| f.se_rate),
        projected_at,
        eta_uncertainty_seconds: eta_spread_ms.map(|ms| (ms / 1_000.0).round() as i64),
        provisional,
        since_t: points.first().map(|pt| pt.t),
        sample_count: points.len(),
        span_ms: match (points.first(), points.last()) {
            (Some(first), Some(last)) => last.t - first.t,
            _ => 0,
        },
        delta_percent: match (points.first(), points.last()) {
            (Some(first), Some(last)) => last.p - first.p,
            _ => 0.0,
        },
        min_sample_count: MIN_SAMPLES,
    }
}

fn empty_fit(key: &str) -> FitResult {
    FitResult {
        key: key.to_string(),
        burn_percent_per_hour: None,
        se_rate_percent_per_hour: None,
        projected_at: None,
        eta_uncertainty_seconds: None,
        provisional: false,
        since_t: None,
        sample_count: 0,
        span_ms: 0,
        delta_percent: 0.0,
        min_sample_count: MIN_SAMPLES,
    }
}

#[allow(clippy::too_many_arguments)]
fn try_candidate(
    points: &[Point],
    sums: &PrefixSums,
    per_segment: f64,
    i: usize,
    j: usize,
    low: &mut f64,
    best: &mut [f64],
    start: &mut [usize],
) {
    let room = *low - best[i] - per_segment + TIE;
    if room < 0.0 {
        return;
    }
    let total = best[i] + segment_cost(points, sums, i, j, room) + per_segment;
    if total < *low - TIE || (total <= *low + TIE && i > start[j]) {
        *low = low.min(total);
        best[j] = total;
        start[j] = i;
    }
}

fn raw_series_slot(samples: &[Sample], idx: usize, max_gap_ms: i64) -> Vec<Point> {
    let mut points: Vec<Point> = Vec::new();
    for sample in samples {
        let Some(p) = sample.p[idx].filter(|v| v.is_finite()) else {
            continue;
        };
        if let Some(prev) = points.last() {
            if prev.p - p >= RESET_DROP || sample.t - prev.t > max_gap_ms {
                points.clear();
            }
        }
        points.push(Point { t: sample.t, p });
    }
    points
}

fn half_step(p: f64) -> f64 {
    if p.is_finite() && p.fract() == 0.0 {
        0.5
    } else {
        0.0
    }
}

fn prefix_sums(points: &[Point]) -> PrefixSums {
    let n = points.len();
    let t0 = points[0].t;
    let mut sums = PrefixSums {
        at: Vec::with_capacity(n),
        t: Vec::with_capacity(n + 1),
        p: Vec::with_capacity(n + 1),
        tt: Vec::with_capacity(n + 1),
        tp: Vec::with_capacity(n + 1),
        pp: Vec::with_capacity(n + 1),
        hh: Vec::with_capacity(n + 1),
    };
    sums.t.push(0.0);
    sums.p.push(0.0);
    sums.tt.push(0.0);
    sums.tp.push(0.0);
    sums.pp.push(0.0);
    sums.hh.push(0.0);

    for (i, pt) in points.iter().enumerate() {
        let ti = (pt.t - t0) as f64 / HOUR_MS;
        let h = half_step(pt.p);
        sums.at.push(ti);
        sums.t.push(sums.t[i] + ti);
        sums.p.push(sums.p[i] + pt.p);
        sums.tt.push(sums.tt[i] + ti * ti);
        sums.tp.push(sums.tp[i] + ti * pt.p);
        sums.pp.push(sums.pp[i] + pt.p * pt.p);
        sums.hh.push(sums.hh[i] + h * h);
    }
    sums
}

fn line_of(sums: &PrefixSums, a: usize, b: usize) -> Line {
    let n = b - a;
    if n < 2 {
        return Line {
            n,
            slope: 0.0,
            rss: (n as f64) * QUANT_VAR,
            sxx: 0.0,
        };
    }
    let nf = n as f64;
    let st = sums.t[b] - sums.t[a];
    let sp = sums.p[b] - sums.p[a];
    let sxx = sums.tt[b] - sums.tt[a] - (st * st) / nf;
    let sxy = sums.tp[b] - sums.tp[a] - (st * sp) / nf;
    let syy = sums.pp[b] - sums.pp[a] - (sp * sp) / nf;
    let slope = if sxx > 0.0 { sxy / sxx } else { 0.0 };
    let rss = (if sxx > 0.0 {
        syy - (sxy * sxy) / sxx
    } else {
        syy
    })
    .max(0.0);
    Line { n, slope, rss, sxx }
}

fn segment_cost(points: &[Point], sums: &PrefixSums, a: usize, b: usize, limit: f64) -> f64 {
    let line = line_of(sums, a, b);
    let band = sums.hh[b] - sums.hh[a];
    let most = limit * QUANT_VAR;
    if line.rss > band {
        let diff = line.rss.sqrt() - band.sqrt();
        if diff * diff > most {
            return f64::INFINITY;
        }
    }
    let nf = (b - a) as f64;
    let mt = (sums.t[b] - sums.t[a]) / nf;
    let mp = (sums.p[b] - sums.p[a]) / nf;
    let mut out = 0.0;
    for (i, pt) in points.iter().enumerate().take(b).skip(a) {
        let e = (pt.p - (mp + line.slope * (sums.at[i] - mt))).abs() - half_step(pt.p);
        if e > 0.0 {
            out += e * e;
            if out > most {
                return f64::INFINITY;
            }
        }
    }
    out / QUANT_VAR
}

fn fit_of(points: &[Point]) -> Option<SlopeFit> {
    if points.len() < MIN_SAMPLES {
        return None;
    }
    let sums = prefix_sums(points);
    let line = line_of(&sums, 0, points.len());
    if !line.sxx.is_finite() || line.sxx <= 0.0 {
        return None;
    }
    let dof = line.n.saturating_sub(2).max(1) as f64;
    let res_var = (line.rss / dof).max(QUANT_VAR);
    let se_rate = (res_var / line.sxx).sqrt();
    (line.slope.is_finite() && se_rate.is_finite()).then_some(SlopeFit {
        rate: line.slope,
        se_rate,
    })
}

fn projection_from_slot(
    points: &[Point],
    fit: Option<SlopeFit>,
    resets_at: Option<&str>,
    max_gap_ms: i64,
    now_ms: i64,
) -> Option<i64> {
    let f = fit?;
    if !f.rate.is_finite() || f.rate <= 0.0 {
        return None;
    }
    let latest = points.last()?;
    if now_ms - latest.t > max_gap_ms {
        return None;
    }
    let mut at = (latest.t as f64) + ((100.0 - latest.p) / f.rate) * HOUR_MS;
    if !at.is_finite() {
        return None;
    }
    at = at.max(now_ms as f64);
    let reset_ms = resets_at.and_then(parse_iso_ms)? as f64;
    if at > reset_ms {
        return None;
    }
    Some(at.round() as i64)
}
