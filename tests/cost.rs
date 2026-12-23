use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ccquota::cost::{CostBridge, ModelCost};
use chrono::{Local, TimeZone};

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

fn local_ymd(epoch_ms: i64) -> String {
    Local
        .timestamp_millis_opt(epoch_ms)
        .single()
        .unwrap()
        .format("%Y-%m-%d")
        .to_string()
}

#[tokio::test]
async fn filters_trailing_seven_local_days_rounds_cents_and_sorts_models_descending() {
    let tmp = tempfile::tempdir().unwrap();
    let now_ms = 1_765_000_000_000i64;
    let eight_days_ago = local_ymd(now_ms - 7 * 86_400_000);
    let seven_days_ago_boundary = local_ymd(now_ms - 6 * 86_400_000);
    let yesterday = local_ymd(now_ms - 86_400_000);
    let today = local_ymd(now_ms);

    let json = serde_json::json!({
        "daily": [
            {
                "date": eight_days_ago,
                "totalCost": 99.99,
                "modelBreakdowns": [
                    { "modelName": "claude-old", "cost": 99.99 }
                ]
            },
            {
                "date": seven_days_ago_boundary,
                "totalCost": 1.234,
                "modelBreakdowns": [
                    { "modelName": "claude-sonnet-4", "cost": 0.734 },
                    { "modelName": "claude-opus-4", "cost": 0.5 }
                ]
            },
            {
                "date": yesterday,
                "totalCost": 2.005,
                "modelBreakdowns": [
                    { "modelName": "claude-opus-4", "cost": 2.005 }
                ]
            },
            {
                "date": today,
                "totalCost": 0.5,
                "modelBreakdowns": [
                    { "modelName": "claude-haiku-4", "cost": 0.5 }
                ]
            }
        ]
    });

    let payload_file = tmp.path().join("daily.json");
    std::fs::write(&payload_file, serde_json::to_vec(&json).unwrap()).unwrap();
    let script = write_script(
        tmp.path(),
        "fake-ccusage",
        &format!(
            "if [ \"$*\" != \"claude daily --json --breakdown\" ]; then exit 2; fi\ncat \"{}\"",
            payload_file.display()
        ),
    );

    let bridge = CostBridge::new(&script);
    let got = bridge.get_cost_at(now_ms).await;

    assert!(!got.stale);
    assert_eq!(got.error, None);
    assert_eq!(got.seven_day_total, 3.74);
    assert_eq!(
        got.models,
        vec![
            ModelCost {
                name: "claude-opus-4".to_string(),
                cost: 2.51,
            },
            ModelCost {
                name: "claude-sonnet-4".to_string(),
                cost: 0.73,
            },
            ModelCost {
                name: "claude-haiku-4".to_string(),
                cost: 0.5,
            },
        ]
    );
}

#[tokio::test]
async fn caches_for_five_minutes_deduplicates_single_flight_and_serves_stale_while_revalidating() {
    let tmp = tempfile::tempdir().unwrap();
    let count_file = tmp.path().join("invocations.log");
    let gate_file = tmp.path().join("release.gate");
    let today = local_ymd(1_765_000_000_000);

    let script = write_script(
        tmp.path(),
        "fake-ccusage",
        &format!(
            "echo x >> \"{count}\"\nn=$(wc -l < \"{count}\" | tr -d ' ')\nif [ \"$n\" -eq 1 ]; then\n  sleep 0.08\n  printf '{{\"daily\":[{{\"date\":\"{today}\",\"totalCost\":1.25,\"modelBreakdowns\":[{{\"modelName\":\"m1\",\"cost\":1.25}}]}}]}}'\nelse\n  while [ ! -f \"{gate}\" ]; do sleep 0.02; done\n  printf '{{\"daily\":[{{\"date\":\"{today}\",\"totalCost\":4.50,\"modelBreakdowns\":[{{\"modelName\":\"m1\",\"cost\":4.50}}]}}]}}'\nfi",
            count = count_file.display(),
            gate = gate_file.display(),
            today = today,
        ),
    );

    let bridge = Arc::new(CostBridge::new(&script));
    let t0 = 1_765_000_000_000i64;

    let b1 = Arc::clone(&bridge);
    let b2 = Arc::clone(&bridge);
    let (r1, r2) = tokio::join!(b1.get_cost_at(t0), b2.get_cost_at(t0));
    assert_eq!(r1.seven_day_total, 1.25);
    assert!(!r1.stale);
    assert_eq!(r1, r2);
    assert_eq!(
        std::fs::read_to_string(&count_file)
            .unwrap()
            .lines()
            .count(),
        1
    );

    let fresh = bridge.get_cost_at(t0 + 299_999).await;
    assert!(!fresh.stale);
    assert_eq!(fresh.seven_day_total, 1.25);
    assert_eq!(
        std::fs::read_to_string(&count_file)
            .unwrap()
            .lines()
            .count(),
        1
    );

    let t_expired = t0 + 300_000;
    let stale1 = bridge.get_cost_at(t_expired).await;
    assert!(stale1.stale);
    assert_eq!(stale1.seven_day_total, 1.25);
    assert_eq!(stale1.error, None);

    let spawn_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while std::fs::read_to_string(&count_file)
        .unwrap_or_default()
        .lines()
        .count()
        < 2
    {
        assert!(
            tokio::time::Instant::now() < spawn_deadline,
            "timed out waiting for background refresh subprocess to start"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let stale2 = bridge.get_cost_at(t_expired + 100).await;
    assert!(stale2.stale);
    assert_eq!(stale2.seven_day_total, 1.25);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(
        std::fs::read_to_string(&count_file)
            .unwrap()
            .lines()
            .count(),
        2
    );

    std::fs::write(&gate_file, "go").unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let cur = bridge.get_cost_at(t_expired + 500).await;
        if !cur.stale {
            assert_eq!(cur.seven_day_total, 4.5);
            assert_eq!(cur.error, None);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for background refresh"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn classifies_enoccusage_etimeout_eparse_eccusage_and_output_cap() {
    let tmp = tempfile::tempdir().unwrap();

    let missing = CostBridge::new(tmp.path().join("no-such-ccusage"));
    let r_missing = missing.get_cost().await;
    assert!(r_missing.stale);
    assert_eq!(r_missing.seven_day_total, 0.0);
    assert_eq!(
        r_missing.error.as_ref().map(|e| e.code.as_str()),
        Some("ENOCCUSAGE")
    );
    assert_eq!(
        r_missing.error.as_ref().map(|e| e.message.as_str()),
        Some("ccusage is not installed or not on PATH.")
    );

    let slow_script = write_script(tmp.path(), "slow-ccusage", "sleep 10");
    let slow = CostBridge::new(&slow_script).with_timeout(Duration::from_millis(120));
    let r_timeout = slow.get_cost().await;
    assert!(r_timeout.stale);
    assert_eq!(
        r_timeout.error.as_ref().map(|e| e.code.as_str()),
        Some("ETIMEOUT")
    );
    assert_eq!(
        r_timeout.error.as_ref().map(|e| e.message.as_str()),
        Some("ccusage did not finish within 20000ms.")
    );

    let early_close_script = write_script(
        tmp.path(),
        "early-close-ccusage",
        "printf '{\"daily\":[]}'\nexec 1>&-\nsleep 10",
    );
    let early_close = CostBridge::new(&early_close_script).with_timeout(Duration::from_millis(120));
    let r_early_close = early_close.get_cost().await;
    assert!(r_early_close.stale);
    assert_eq!(
        r_early_close.error.as_ref().map(|e| e.code.as_str()),
        Some("ETIMEOUT")
    );

    let bad_json_script = write_script(tmp.path(), "bad-json", "printf 'not-json-at-all'");
    let bad_json = CostBridge::new(&bad_json_script);
    let r_parse = bad_json.get_cost().await;
    assert!(r_parse.stale);
    assert_eq!(
        r_parse.error.as_ref().map(|e| e.code.as_str()),
        Some("EPARSE")
    );

    let fail_script = write_script(
        tmp.path(),
        "fail-ccusage",
        "echo 'Error at /Users/secret_operator/.claude/transcripts.jsonl' >&2; exit 1",
    );
    let failing = CostBridge::new(&fail_script);
    let r_fail = failing.get_cost().await;
    assert!(r_fail.stale);
    let err = r_fail.error.expect("ECCUSAGE error");
    assert_eq!(err.code, "ECCUSAGE");
    assert_eq!(
        err.message,
        "ccusage exited with an error. See the ccquota log."
    );
    assert!(!err.message.contains("secret_operator"));

    let flood_script = write_script(tmp.path(), "flood-ccusage", "head -c 4096 /dev/zero");
    let capped = CostBridge::new(&flood_script).with_max_buffer(1024);
    let r_capped = capped.get_cost().await;
    assert_eq!(
        r_capped.error.as_ref().map(|e| e.code.as_str()),
        Some("ECCUSAGE")
    );
}

#[tokio::test]
async fn stop_sends_sigterm_to_inflight_ccusage_child() {
    let tmp = tempfile::tempdir().unwrap();
    let started_file = tmp.path().join("started");
    let term_file = tmp.path().join("got-sigterm");

    let script = write_script(
        tmp.path(),
        "trapping-ccusage",
        &format!(
            "trap 'echo term > \"{}\"; exit 143' TERM\necho up > \"{}\"\nwhile :; do sleep 0.05; done",
            term_file.display(),
            started_file.display()
        ),
    );

    let bridge = Arc::new(CostBridge::new(&script));
    let bg_bridge = Arc::clone(&bridge);
    let join = tokio::spawn(async move { bg_bridge.get_cost().await });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !started_file.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for child startup"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    bridge.stop().await;
    let res = join.await.unwrap();
    assert!(res.stale);
    assert!(term_file.exists(), "inflight ccusage must receive SIGTERM");

    let immediate_marker = tmp.path().join("survived");
    let race_script = write_script(
        tmp.path(),
        "race-ccusage",
        &format!(
            "sleep 0.3\necho survived > \"{}\"",
            immediate_marker.display()
        ),
    );
    let race_bridge = Arc::new(CostBridge::new(&race_script));
    let bg_race = Arc::clone(&race_bridge);
    let race_join = tokio::spawn(async move { bg_race.get_cost().await });
    tokio::task::yield_now().await;
    race_bridge.stop().await;
    let _ = race_join.await.unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(
        !immediate_marker.exists(),
        "child must not survive immediate stop() across spawn window"
    );
}
