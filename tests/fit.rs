use std::time::Instant;

use ccquota::fit::{fit_key, FitResult, Sample, HISTORY_CAPACITY};
use ccquota::types::format_iso_ms;

const H_MS: i64 = 3_600_000;
const IV_MS: i64 = 120_000;
const MAX_GAP_MS: i64 = IV_MS * 6;
const BASE_NOW_MS: i64 = 1_760_000_000_000;
const OFFSETS: [f64; 10] = [0.05, 0.15, 0.25, 0.35, 0.45, 0.55, 0.65, 0.75, 0.85, 0.95];

type RegimeCase<'a> = (&'a str, &'a [(f64, f64)], f64);

struct SyntheticSeries {
    pts: Vec<Sample>,
    truth: f64,
    now_ms: i64,
}

fn js_round(v: f64) -> f64 {
    (v + 0.5).floor()
}

fn readings(
    segments: &[(f64, f64)],
    start: f64,
    offset: f64,
    step: f64,
    now_ms: i64,
) -> SyntheticSeries {
    let hours: f64 = segments.iter().map(|(h, _)| *h).sum();
    let n = js_round((hours * (H_MS as f64)) / (IV_MS as f64)) as usize + 1;
    let usage = |h: f64| -> f64 {
        let mut v = start + offset;
        let mut from = 0.0;
        for &(d, rate) in segments {
            v += rate * (h - from).max(0.0).min(d);
            from += d;
        }
        v
    };
    let read = |v: f64| -> f64 {
        if (step - 1.0).abs() < 1e-12 {
            js_round(v)
        } else {
            js_round(v * 10.0) / 10.0
        }
    };

    let all: Vec<Sample> = (0..n)
        .map(|i| {
            let t = now_ms - ((n - 1 - i) as i64) * IV_MS;
            let h = ((i as i64) * IV_MS) as f64 / (H_MS as f64);
            Sample {
                t,
                p: [None, Some(read(usage(h))), None],
            }
        })
        .collect();
    let skip = all.len().saturating_sub(HISTORY_CAPACITY);
    SyntheticSeries {
        pts: all[skip..].to_vec(),
        truth: usage(hours),
        now_ms,
    }
}

fn fit_weekly(series: &SyntheticSeries, reset_in_hours: Option<f64>) -> FitResult {
    let reset_iso =
        reset_in_hours.map(|h| format_iso_ms(series.now_ms + (h * (H_MS as f64)) as i64));
    fit_key(
        &series.pts,
        "weekly",
        reset_iso.as_deref(),
        MAX_GAP_MS,
        series.now_ms,
    )
}

fn assert_near(got: Option<f64>, want: f64, within: f64, what: &str) {
    let val = got.unwrap_or_else(|| panic!("{what}: expected Some, got None"));
    assert!(
        (val - want).abs() <= within,
        "{what}: {val} is not within {within} of {want}"
    );
}

#[test]
fn steady_burn_reads_its_rate_slow_ones_included() {
    for step in [1.0, 0.1] {
        let unit = if step == 1.0 {
            "whole points"
        } else {
            "tenths"
        };
        for rate in [0.3, 0.65, 1.0, 1.5, 3.0] {
            for offset in OFFSETS {
                let f = fit_weekly(
                    &readings(&[(12.0, rate)], 20.0, offset, step, BASE_NOW_MS),
                    Some(160.0),
                );
                assert_near(
                    f.burn_percent_per_hour,
                    rate,
                    rate * 0.05,
                    &format!("{rate} %/hr, offset {offset} ({unit})"),
                );
            }
        }
    }
}

#[test]
fn steady_burn_reaching_cap_before_reset_projects_eta() {
    for step in [1.0, 0.1] {
        let unit = if step == 1.0 {
            "whole points"
        } else {
            "tenths"
        };
        for rate in [0.65, 1.0, 3.0] {
            for offset in OFFSETS {
                let r = readings(&[(12.0, rate)], 20.0, offset, step, BASE_NOW_MS);
                let f = fit_weekly(&r, Some(160.0));
                let projected = f.projected_at.unwrap_or_else(|| {
                    panic!("{rate} %/hr, offset {offset} ({unit}): no projection")
                });
                let truth = (100.0 - r.truth) / rate;
                let got_hours = (projected - r.now_ms) as f64 / (H_MS as f64);
                assert_near(
                    Some(got_hours),
                    truth,
                    truth * 0.25,
                    &format!("cap at {rate} %/hr, offset {offset}, hours ({unit})"),
                );
            }
        }
    }
}

#[test]
fn rate_is_current_runs_after_regime_changes() {
    let cases: [RegimeCase<'_>; 6] = [
        ("idle, then a burn", &[(6.0, 0.0), (3.0, 3.0)], 3.0),
        ("slow, then fast", &[(6.0, 1.0), (3.0, 5.0)], 5.0),
        ("fast, then slow", &[(4.0, 4.0), (5.0, 1.0)], 1.0),
        (
            "burn, lunch, burn",
            &[(3.0, 3.0), (1.0, 0.0), (2.0, 3.0)],
            3.0,
        ),
        ("three rates", &[(3.0, 1.0), (3.0, 4.0), (3.0, 2.0)], 2.0),
        ("idle, then a slow burn", &[(5.0, 0.0), (7.0, 0.8)], 0.8),
    ];
    for step in [1.0, 0.1] {
        let unit = if step == 1.0 {
            "whole points"
        } else {
            "tenths"
        };
        for (name, segments, rate) in cases {
            for offset in OFFSETS {
                let f = fit_weekly(
                    &readings(segments, 20.0, offset, step, BASE_NOW_MS),
                    Some(160.0),
                );
                assert_near(
                    f.burn_percent_per_hour,
                    rate,
                    rate * 0.06,
                    &format!("{name}, offset {offset} ({unit})"),
                );
            }
        }
    }
}

#[test]
fn idle_and_post_burn_stops_read_zero_with_no_projection() {
    for step in [1.0, 0.1] {
        let unit = if step == 1.0 {
            "whole points"
        } else {
            "tenths"
        };
        for offset in OFFSETS {
            let f = fit_weekly(
                &readings(&[(12.0, 0.0)], 20.0, offset, step, BASE_NOW_MS),
                Some(160.0),
            );
            assert_near(
                f.burn_percent_per_hour,
                0.0,
                0.005,
                &format!("idle offset {offset} ({unit})"),
            );
            assert_eq!(f.projected_at, None);
        }
    }

    let stops: [RegimeCase<'_>; 3] = [
        (
            "3 %/hr in whole points, 45 minutes on",
            &[(6.0, 3.0), (0.75, 0.0)],
            1.0,
        ),
        (
            "0.65 %/hr in whole points, 3 hours on",
            &[(8.0, 0.65), (3.0, 0.0)],
            1.0,
        ),
        (
            "3 %/hr in tenths, 30 minutes on",
            &[(6.0, 3.0), (0.5, 0.0)],
            0.1,
        ),
    ];
    for (name, segments, step) in stops {
        for offset in OFFSETS {
            let f = fit_weekly(
                &readings(segments, 20.0, offset, step, BASE_NOW_MS),
                Some(160.0),
            );
            assert_near(
                f.burn_percent_per_hour,
                0.0,
                0.005,
                &format!("{name}, offset {offset}"),
            );
            assert_eq!(f.projected_at, None, "{name}, offset {offset}: projected");
        }
    }
}

#[test]
fn eta_uncertainty_is_non_null_even_when_projected_at_is_null() {
    let r = readings(&[(12.0, 0.3)], 20.0, 0.25, 1.0, BASE_NOW_MS);
    let clears_before_cap = fit_weekly(&r, Some(10.0));
    assert!(clears_before_cap.burn_percent_per_hour.unwrap() > 0.25);
    assert_eq!(clears_before_cap.projected_at, None);
    assert!(clears_before_cap.eta_uncertainty_seconds.is_some());
    assert!(!clears_before_cap.provisional);

    let no_reset = fit_weekly(&r, None);
    assert_eq!(no_reset.projected_at, None);
    assert!(no_reset.eta_uncertainty_seconds.is_some());
    assert!(!no_reset.provisional);
}

#[test]
fn reset_drop_and_max_gap_break_contiguous_run() {
    let samples = vec![
        Sample {
            t: BASE_NOW_MS - 5 * IV_MS,
            p: [Some(80.0), None, None],
        },
        Sample {
            t: BASE_NOW_MS - 4 * IV_MS,
            p: [Some(82.0), None, None],
        },
        Sample {
            t: BASE_NOW_MS - 3 * IV_MS,
            p: [Some(5.0), None, None],
        },
        Sample {
            t: BASE_NOW_MS - 2 * IV_MS,
            p: [Some(7.0), None, None],
        },
        Sample {
            t: BASE_NOW_MS - IV_MS,
            p: [Some(9.0), None, None],
        },
        Sample {
            t: BASE_NOW_MS,
            p: [Some(11.0), None, None],
        },
    ];
    let f = fit_key(
        &samples,
        "session",
        Some(&format_iso_ms(BASE_NOW_MS + 5 * H_MS)),
        MAX_GAP_MS,
        BASE_NOW_MS,
    );
    assert_eq!(f.sample_count, 4);
    assert_eq!(f.since_t, Some(BASE_NOW_MS - 3 * IV_MS));
    assert_eq!(f.delta_percent, 6.0);
}

#[test]
fn fit_over_full_noisy_trace_stays_under_2000_ms() {
    let mut seed: u64 = 7;
    let mut random = || -> f64 {
        seed = (seed * 1_103_515_245 + 12_345) % 2_147_483_648;
        (seed as f64) / 2_147_483_648.0
    };

    let pts: Vec<Sample> = (0..HISTORY_CAPACITY)
        .map(|i| {
            let t = BASE_NOW_MS - ((HISTORY_CAPACITY - 1 - i) as i64) * IV_MS;
            let val = js_round(10.0 * (20.0 + (i as f64) * 0.01 + (random() - 0.5) * 0.9)) / 10.0;
            Sample {
                t,
                p: [None, Some(val), None],
            }
        })
        .collect();

    let series = SyntheticSeries {
        pts,
        truth: 0.0,
        now_ms: BASE_NOW_MS,
    };
    let started = Instant::now();
    let _ = fit_weekly(&series, Some(160.0));
    let elapsed = started.elapsed();
    assert!(
        elapsed.as_millis() < 2_000,
        "took {:.1} ms",
        elapsed.as_secs_f64() * 1_000.0
    );
}
