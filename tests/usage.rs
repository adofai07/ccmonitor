use std::time::Duration;

use ccquota::credentials::Credentials;
use ccquota::paths::Env;
use ccquota::types::{format_iso_ms, Report, ReportLimit, ReportLimits};
use ccquota::usage::{
    empty_quota, fetch_usage, get_quota, normalize, report_conflicts, seconds_until, with_held,
    with_report, LimitState, PlanInfo,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const NOW_MS: i64 = 1_760_000_000_000;

fn test_creds() -> Credentials {
    Credentials {
        access_token: "sk-ant-oat01-super-secret-token-xyz".to_string(),
        expires_at: Some(NOW_MS + 3_600_000),
        subscription_type: Some("max".to_string()),
        rate_limit_tier: Some("default_claude_max_20x".to_string()),
    }
}

fn test_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

async fn spawn_single_http_response(
    raw_response: Vec<u8>,
    delay_before_body: Option<Duration>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf).await;
            if let Some(delay) = delay_before_body {
                tokio::time::sleep(delay).await;
            }
            let _ = stream.write_all(&raw_response).await;
            let _ = stream.shutdown().await;
        }
    });
    format!("http://{addr}/api/oauth/usage")
}

#[tokio::test]
async fn payload_keys_sniff_accepts_every_known_key_including_cinder_cove() {
    let client = test_client();
    let creds = test_creds();

    let keys = [
        "five_hour",
        "seven_day",
        "seven_day_oauth_apps",
        "seven_day_opus",
        "seven_day_sonnet",
        "cinder_cove",
        "extra_usage",
        "limits",
    ];
    for key in keys {
        let body = serde_json::to_string(&json!({ key: null })).unwrap();
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let url = spawn_single_http_response(resp.into_bytes(), None).await;
        let got = fetch_usage(&client, &url, &creds).await.unwrap();
        assert!(got.get(key).is_some(), "expected key {key} to pass sniff");
    }

    let bogus = r#"{"unrelated":123}"#;
    let resp = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
        bogus.len(),
        bogus
    );
    let url = spawn_single_http_response(resp.into_bytes(), None).await;
    let err = fetch_usage(&client, &url, &creds).await.unwrap_err();
    assert_eq!(err.code, "EAPI");
    assert_eq!(err.status, Some(200));
    assert_eq!(
        err.message,
        "Usage endpoint returned a body with no usage fields."
    );
}

#[test]
fn normalize_extracts_five_hour_seven_day_fable_and_preserves_window_order() {
    let reset_session = format_iso_ms(NOW_MS + 7_200_000);
    let reset_weekly = format_iso_ms(NOW_MS + 300_000_000);
    let reset_fable = format_iso_ms(NOW_MS + 400_000_000);

    let raw = json!({
        "five_hour": { "utilization": 34.0, "resets_at": reset_session },
        "seven_day": { "utilization": 62.0, "resets_at": reset_weekly },
        "cinder_cove": { "utilization": 99.0, "resets_at": reset_fable },
        "extra_usage": { "is_enabled": true, "disabled_reason": null },
        "limits": [
            { "kind": "session", "percent": 33.0, "resets_at": reset_session, "is_active": false },
            { "kind": "weekly_all", "percent": 61.0, "resets_at": reset_weekly, "is_active": true },
            {
                "kind": "weekly_scoped",
                "percent": 15.0,
                "resets_at": null,
                "is_active": false,
                "scope": { "model": { "display_name": "Fable" } }
            }
        ]
    });

    let quota = normalize(
        Some(&raw),
        PlanInfo {
            subscription_type: Some("max".to_string()),
            rate_limit_tier: Some("default_claude_max_20x".to_string()),
        },
        false,
        NOW_MS,
    );

    assert_eq!(quota.limits.len(), 3);
    assert_eq!(quota.limits[0].key, "session");
    assert_eq!(quota.limits[0].percent, Some(34.0));
    assert!(!quota.limits[0].dormant);
    assert!(!quota.limits[0].is_active);
    assert_eq!(quota.limits[0].resets_in_seconds, Some(7_200));

    assert_eq!(quota.limits[1].key, "weekly");
    assert_eq!(quota.limits[1].percent, Some(62.0));
    assert!(quota.limits[1].is_active);
    assert!(!quota.limits[1].dormant);

    assert_eq!(quota.limits[2].key, "fable");
    assert_eq!(quota.limits[2].percent, Some(15.0));
    assert!(quota.limits[2].dormant);
    assert!(!quota.limits[2].is_active);
    assert_eq!(quota.limits[2].resets_at, None);
    assert_eq!(quota.limits[2].resets_in_seconds, None);

    assert!(quota.extra_usage.enabled);
    assert_eq!(quota.raw, None);

    let serialized = serde_json::to_string(&quota).unwrap();
    assert!(!serialized.contains("\"raw\""));
    let s_pos = serialized.find("\"windows\":{\"session\"").unwrap();
    let w_pos = serialized[s_pos..].find("\"weekly\"").unwrap() + s_pos;
    let f_pos = serialized[s_pos..].find("\"fable\"").unwrap() + s_pos;
    assert!(s_pos < w_pos && w_pos < f_pos);

    let fallback_raw = json!({
        "limits": [
            { "kind": "session", "percent": 12.0, "resets_at": reset_session, "is_active": true },
            { "kind": "weekly_all", "percent": 45.0, "resets_at": reset_weekly, "is_active": true }
        ]
    });
    let fallback = normalize(Some(&fallback_raw), PlanInfo::default(), true, NOW_MS);
    assert_eq!(fallback.limits[0].percent, Some(12.0));
    assert_eq!(fallback.limits[1].percent, Some(45.0));
    assert_eq!(fallback.limits[2].percent, None);
    assert!(!fallback.limits[2].dormant);
    assert_eq!(fallback.limits[2].state, LimitState::Unknown);
    assert_eq!(fallback.raw, Some(fallback_raw));

    let empty_with_raw = empty_quota(true, NOW_MS);
    let empty_json: Value = serde_json::to_value(&empty_with_raw).unwrap();
    assert_eq!(empty_json.get("raw"), Some(&Value::Null));
}

#[tokio::test]
async fn error_ordering_redaction_retry_after_and_transport_classification() {
    let client = test_client();
    let creds = test_creds();

    let in_band_rl = r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#;
    let resp_200_rl = format!(
        "HTTP/1.1 200 OK\r\nretry-after: 45\r\ncontent-length: {}\r\n\r\n{}",
        in_band_rl.len(),
        in_band_rl
    );
    let url = spawn_single_http_response(resp_200_rl.into_bytes(), None).await;
    let err = fetch_usage(&client, &url, &creds).await.unwrap_err();
    assert_eq!(err.code, "ERATE");
    assert_eq!(err.status, Some(200));
    assert_eq!(err.retry_after_seconds, Some(45.0));

    let resp_401_rl = format!(
        "HTTP/1.1 401 Unauthorized\r\nretry-after: 30\r\ncontent-length: {}\r\n\r\n{}",
        in_band_rl.len(),
        in_band_rl
    );
    let url = spawn_single_http_response(resp_401_rl.into_bytes(), None).await;
    let err = fetch_usage(&client, &url, &creds).await.unwrap_err();
    assert_eq!(err.code, "ERATE");
    assert_eq!(err.status, Some(401));

    let resp_401 = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 2\r\n\r\n{}".to_vec();
    let url = spawn_single_http_response(resp_401, None).await;
    let err = fetch_usage(&client, &url, &creds).await.unwrap_err();
    assert_eq!(err.code, "EAUTH");
    assert_eq!(err.status, Some(401));
    assert!(err.message.contains("sk-ant-oat01…(35 chars)"));
    assert!(!err.message.contains(&creds.access_token));

    let resp_429 =
        b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 180\r\ncontent-length: 2\r\n\r\n{}"
            .to_vec();
    let url = spawn_single_http_response(resp_429, None).await;
    let err = fetch_usage(&client, &url, &creds).await.unwrap_err();
    assert_eq!(err.code, "ERATE");
    assert_eq!(err.status, Some(429));
    assert_eq!(err.retry_after_seconds, Some(180.0));

    let resp_429_bad_hdr =
        b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\ncontent-length: 2\r\n\r\n{}".to_vec();
    let url = spawn_single_http_response(resp_429_bad_hdr, None).await;
    let err = fetch_usage(&client, &url, &creds).await.unwrap_err();
    assert_eq!(err.code, "ERATE");
    assert_eq!(err.retry_after_seconds, None);

    for code_num in [403u16, 502u16] {
        let resp = format!("HTTP/1.1 {code_num} Error\r\ncontent-length: 2\r\n\r\n{{}}");
        let url = spawn_single_http_response(resp.into_bytes(), None).await;
        let err = fetch_usage(&client, &url, &creds).await.unwrap_err();
        assert_eq!(err.code, "EAPI");
        assert_eq!(err.status, Some(code_num));
        assert_eq!(
            err.message,
            format!("Usage endpoint returned HTTP {code_num}.")
        );
    }

    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);
    let conn_err = fetch_usage(&client, &format!("http://{closed_addr}/usage"), &creds)
        .await
        .unwrap_err();
    assert_eq!(conn_err.code, "ENET");
    assert_eq!(conn_err.message, "Connection to api.anthropic.com failed.");

    let tls_alert = vec![0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x28];
    let tls_http_url = spawn_single_http_response(tls_alert, None).await;
    let tls_url = tls_http_url.replacen("http://", "https://", 1);
    let tls_err = fetch_usage(&client, &tls_url, &creds).await.unwrap_err();
    assert_eq!(tls_err.code, "ENET");
    assert!(
        tls_err.message.contains("TLS verification failed"),
        "unexpected TLS message: {}",
        tls_err.message
    );

    let dns_err = fetch_usage(
        &client,
        "https://nonexistent-ccquota-host.invalid/api/oauth/usage",
        &creds,
    )
    .await
    .unwrap_err();
    assert_eq!(dns_err.code, "ENET");
    assert_eq!(
        dns_err.message,
        "Cannot resolve api.anthropic.com — offline?"
    );

    let timeout_url = spawn_single_http_response(
        b"HTTP/1.1 200 OK\r\n\r\n{}".to_vec(),
        Some(Duration::from_millis(5_300)),
    )
    .await;
    let body_stall_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let body_stall_addr = body_stall_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = body_stall_listener.accept().await {
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 64\r\n\r\n{")
                .await;
            tokio::time::sleep(Duration::from_millis(5_500)).await;
        }
    });
    let body_stall_url = format!("http://{body_stall_addr}/api/oauth/usage");

    let (timeout_res, stall_res) = tokio::join!(
        fetch_usage(&client, &timeout_url, &creds),
        fetch_usage(&client, &body_stall_url, &creds),
    );
    let timeout_err = timeout_res.unwrap_err();
    assert_eq!(timeout_err.code, "ENET");
    assert_eq!(timeout_err.message, "Request timed out after 5000ms.");

    let stall_err = stall_res.unwrap_err();
    assert_eq!(stall_err.code, "ENET");
    assert_eq!(
        stall_err.message,
        "Response body stalled and timed out after 5000ms."
    );
}

#[tokio::test]
async fn get_quota_maps_missing_credentials_before_network() {
    let tmp = tempfile::tempdir().unwrap();
    let env = Env {
        home: tmp.path().to_path_buf(),
        ccquota_credentials_path: Some(tmp.path().join("absent.json")),
        ..Env::default()
    };
    let err = get_quota(&test_client(), &env).await.unwrap_err();
    assert_eq!(err.code, "ENOCREDS");
    assert_eq!(err.status, None);
}

#[test]
fn tier_thresholds_and_pace_warnings_follow_window_elapsed_rules() {
    let tier_cases = [
        (Some("default_claude_max_20x"), 99.75),
        (Some("default_claude_max_5x"), 99.0),
        (Some("constructor"), 95.0),
        (None, 95.0),
    ];
    for (tier, expected_crit) in tier_cases {
        let q = normalize(
            Some(&json!({
                "five_hour": {
                    "utilization": expected_crit,
                    "resets_at": format_iso_ms(NOW_MS + 1_000_000)
                }
            })),
            PlanInfo {
                subscription_type: Some("max".to_string()),
                rate_limit_tier: tier.map(str::to_owned),
            },
            false,
            NOW_MS,
        );
        assert_eq!(q.thresholds.critical_percent, expected_crit);
        assert_eq!(q.limits[0].state, LimitState::Critical);
    }

    let session_early_reset = format_iso_ms(NOW_MS + 9_000_000);
    let session_late_reset = format_iso_ms(NOW_MS + 1_800_000);
    let warn_q = normalize(
        Some(&json!({
            "five_hour": { "utilization": 92.0, "resets_at": session_early_reset },
            "seven_day": { "utilization": 76.0, "resets_at": format_iso_ms(NOW_MS + 400_000_000) }
        })),
        PlanInfo {
            subscription_type: None,
            rate_limit_tier: Some("default_claude_max_20x".to_string()),
        },
        false,
        NOW_MS,
    );
    assert_eq!(warn_q.limits[0].state, LimitState::Warning);
    assert_eq!(warn_q.limits[1].state, LimitState::Warning);

    let caught_up_q = normalize(
        Some(&json!({
            "five_hour": { "utilization": 92.0, "resets_at": session_late_reset },
            "seven_day": { "utilization": 76.0, "resets_at": format_iso_ms(NOW_MS + 60_000_000) }
        })),
        PlanInfo {
            subscription_type: None,
            rate_limit_tier: Some("default_claude_max_20x".to_string()),
        },
        false,
        NOW_MS,
    );
    assert_eq!(caught_up_q.limits[0].state, LimitState::Normal);
    assert_eq!(caught_up_q.limits[1].state, LimitState::Normal);

    assert_eq!(
        seconds_until(Some(&format_iso_ms(NOW_MS - 5_000)), NOW_MS),
        Some(0)
    );
    assert_eq!(
        seconds_until(Some(&format_iso_ms(NOW_MS + 1_500)), NOW_MS),
        Some(2)
    );
    assert_eq!(seconds_until(None, NOW_MS), None);
}

#[test]
fn with_report_with_held_and_report_conflicts_preserve_rounding_and_null_reset_semantics() {
    let reset = format_iso_ms(NOW_MS + 300_000_000);
    let later_reset = format_iso_ms(NOW_MS + 400_000_000);
    let past_reset = format_iso_ms(NOW_MS - 1_000);

    let base = normalize(
        Some(&json!({
            "five_hour": { "utilization": 41.0, "resets_at": reset },
            "seven_day": { "utilization": 50.0, "resets_at": reset },
            "limits": [
                { "kind": "weekly_scoped", "percent": 12.0, "resets_at": reset, "is_active": true,
                  "scope": { "model": { "display_name": "fable" } } }
            ]
        })),
        PlanInfo::default(),
        false,
        NOW_MS,
    );

    let tenths_report = Report {
        v: 2,
        at: NOW_MS + 5_000,
        limits: ReportLimits {
            session: Some(ReportLimit {
                percent: 41.2,
                resets_at: Some(reset.clone()),
                fell: None,
            }),
            weekly: Some(ReportLimit {
                percent: 50.0,
                resets_at: None,
                fell: None,
            }),
        },
        mark: Some("r1:100".to_string()),
    };
    assert!(!report_conflicts(Some(&base), &tenths_report, NOW_MS));
    let merged = with_report(Some(&base), &tenths_report, NOW_MS);
    assert_eq!(merged.limits[0].percent, Some(41.2));
    assert_eq!(merged.limits[2].percent, Some(12.0));
    assert_eq!(merged.fetched_at, format_iso_ms(NOW_MS + 5_000));

    let null_reset_report = Report {
        v: 2,
        at: NOW_MS + 10_000,
        limits: ReportLimits {
            session: None,
            weekly: Some(ReportLimit {
                percent: 55.5,
                resets_at: None,
                fell: None,
            }),
        },
        mark: Some("r2:200".to_string()),
    };
    let with_null_reset = with_report(Some(&base), &null_reset_report, NOW_MS);
    assert_eq!(with_null_reset.limits[1].percent, Some(55.5));
    assert_eq!(
        with_null_reset.limits[1].resets_at.as_deref(),
        Some(reset.as_str())
    );

    let drop_without_fell = Report {
        v: 2,
        at: NOW_MS + 15_000,
        limits: ReportLimits {
            session: None,
            weekly: Some(ReportLimit {
                percent: 30.0,
                resets_at: None,
                fell: None,
            }),
        },
        mark: Some("r3:300".to_string()),
    };
    assert!(report_conflicts(Some(&base), &drop_without_fell, NOW_MS));
    let ignored_drop = with_report(Some(&base), &drop_without_fell, NOW_MS);
    assert_eq!(ignored_drop.limits[1].percent, Some(50.0));

    let drop_with_fell = Report {
        v: 2,
        at: NOW_MS + 15_000,
        limits: ReportLimits {
            session: None,
            weekly: Some(ReportLimit {
                percent: 30.0,
                resets_at: Some(reset.clone()),
                fell: Some(true),
            }),
        },
        mark: Some("r3:300".to_string()),
    };
    assert!(!report_conflicts(Some(&base), &drop_with_fell, NOW_MS));
    let accepted_drop = with_report(Some(&base), &drop_with_fell, NOW_MS);
    assert_eq!(accepted_drop.limits[1].percent, Some(30.0));

    let expired_report = Report {
        v: 2,
        at: NOW_MS + 15_000,
        limits: ReportLimits {
            session: None,
            weekly: Some(ReportLimit {
                percent: 10.0,
                resets_at: Some(past_reset),
                fell: None,
            }),
        },
        mark: None,
    };
    assert!(!report_conflicts(Some(&base), &expired_report, NOW_MS));
    assert_eq!(
        with_report(Some(&base), &expired_report, NOW_MS).limits[1].percent,
        Some(50.0)
    );

    let cold_from_report = with_report(None, &tenths_report, NOW_MS + 20_000);
    assert_eq!(cold_from_report.fetched_at, format_iso_ms(NOW_MS + 5_000));
    assert_eq!(cold_from_report.limits[0].percent, Some(41.2));

    let fresh_poll = normalize(
        Some(&json!({
            "five_hour": { "utilization": 41.0, "resets_at": reset },
            "seven_day": { "utilization": 48.0, "resets_at": reset }
        })),
        PlanInfo::default(),
        false,
        NOW_MS + 30_000,
    );
    let held_folded = with_held(&fresh_poll, Some(&merged), NOW_MS + 30_000);
    assert_eq!(held_folded.limits[0].percent, Some(41.2));
    assert_eq!(held_folded.limits[1].percent, Some(48.0));

    let held_later_window = normalize(
        Some(&json!({
            "five_hour": { "utilization": 3.0, "resets_at": later_reset }
        })),
        PlanInfo::default(),
        false,
        NOW_MS + 25_000,
    );
    let later_wins = with_held(&fresh_poll, Some(&held_later_window), NOW_MS + 30_000);
    assert_eq!(later_wins.limits[0].percent, Some(3.0));
    assert_eq!(
        later_wins.limits[0].resets_at.as_deref(),
        Some(later_reset.as_str())
    );
}
