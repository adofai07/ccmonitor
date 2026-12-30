use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::Value;

use ccquota::cli;
use ccquota::paths::Env;

fn ccquota_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ccquota"))
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn setup_sandbox(tmp: &Path) -> Env {
    let home = tmp.join("home");
    let cache = tmp.join("cache");
    let state = tmp.join("state");
    let claude = tmp.join("claude");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&claude).unwrap();
    std::fs::write(
        claude.join(".claude.json"),
        r#"{"oauthAccount":{"accountUuid":"test-account-uuid-1234"}}"#,
    )
    .unwrap();
    std::fs::write(claude.join("settings.json"), "{}\n").unwrap();

    Env {
        home,
        cwd: tmp.to_path_buf(),
        xdg_cache_home: Some(cache),
        xdg_state_home: Some(state),
        claude_config_dir: Some(claude.clone()),
        ccquota_credentials_path: Some(claude.join(".credentials.json")),
        ccquota_update: Some("off".to_string()),
        ..Env::default()
    }
}

fn configure_cmd(cmd: &mut Command, env: &Env) {
    cmd.env("HOME", &env.home)
        .env("XDG_CACHE_HOME", env.xdg_cache_home.as_ref().unwrap())
        .env("XDG_STATE_HOME", env.xdg_state_home.as_ref().unwrap())
        .env("CLAUDE_CONFIG_DIR", env.claude_config_dir.as_ref().unwrap())
        .env(
            "CCQUOTA_CREDENTIALS_PATH",
            env.ccquota_credentials_path.as_ref().unwrap(),
        )
        .env("CCQUOTA_UPDATE", "off")
        .current_dir(&env.cwd);
}

#[test]
fn help_unknown_and_missing_creds_json_return_expected_exit_codes_and_messages() {
    let tmp = tempfile::tempdir().unwrap();
    let env = setup_sandbox(tmp.path());

    for flag in [vec![], vec!["--help"], vec!["-h"], vec!["help"]] {
        let mut cmd = Command::new(ccquota_bin());
        configure_cmd(&mut cmd, &env);
        cmd.args(&flag);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "flag={flag:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.starts_with("ccquota — live Claude Code subscription quota"));
    }

    let mut bad = Command::new(ccquota_bin());
    configure_cmd(&mut bad, &env);
    bad.arg("bogus");
    let bad_out = bad.output().unwrap();
    assert_eq!(bad_out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_out.stderr).starts_with("ccquota: unknown command: bogus"));

    let mut bad_sl = Command::new(ccquota_bin());
    configure_cmd(&mut bad_sl, &env);
    bad_sl.args(["statusline", "bogus"]);
    let bad_sl_out = bad_sl.output().unwrap();
    assert_eq!(bad_sl_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bad_sl_out.stderr).contains("unknown statusline command: bogus")
    );

    let mut json_cmd = Command::new(ccquota_bin());
    configure_cmd(&mut json_cmd, &env);
    json_cmd.arg("json");
    let json_out = json_cmd.output().unwrap();
    assert_eq!(json_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&json_out.stderr).contains("ENOCREDS"),
        "stderr={}",
        String::from_utf8_lossy(&json_out.stderr)
    );
}

#[test]
fn statusline_install_and_hook_execution_format_output_and_write_fresh_report() {
    let tmp = tempfile::tempdir().unwrap();
    let env = setup_sandbox(tmp.path());

    let mut off_env = env.clone();
    off_env.ccquota_statusline = Some("off".to_string());
    assert_eq!(
        cli::run(
            off_env,
            vec!["statusline".to_string(), "install".to_string()]
        ),
        1
    );

    let mut install_cmd = Command::new(ccquota_bin());
    configure_cmd(&mut install_cmd, &env);
    install_cmd.args(["statusline", "install"]);
    let install_out = install_cmd.output().unwrap();
    assert_eq!(install_out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&install_out.stdout)
        .contains("set Claude Code's status line (it was unset)"));

    let settings: Value = serde_json::from_str(
        &std::fs::read_to_string(
            env.claude_config_dir
                .as_ref()
                .unwrap()
                .join("settings.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(settings["statusLine"]["command"]
        .as_str()
        .unwrap()
        .contains("statusline"));
    assert!(env
        .xdg_state_home
        .as_ref()
        .unwrap()
        .join("ccusageviz/statusline-installed.json")
        .is_file());

    let (line, expected_at_ms) = seed_statusline_report(&env, "sess-abc", "Opus 4.7", 37.0);
    assert!(
        line.contains("Opus 4.7 · week 37% · ") && line.contains(" left"),
        "unexpected statusline stdout: {line}"
    );

    let cache_entries: Vec<_> =
        std::fs::read_dir(env.xdg_cache_home.as_ref().unwrap().join("ccusageviz"))
            .unwrap()
            .flatten()
            .collect();
    let report_entry = cache_entries
        .iter()
        .find(|e| e.file_name().to_string_lossy().starts_with("statusline-"))
        .expect("fresh statusline report");
    let report: Value =
        serde_json::from_slice(&std::fs::read(report_entry.path()).unwrap()).unwrap();
    assert_eq!(report["v"], 2);
    assert_eq!(report["at"].as_i64(), Some(expected_at_ms));
}

fn seed_statusline_report(env: &Env, session_id: &str, model: &str, percent: f64) -> (String, i64) {
    let now_sec = Utc::now().timestamp();
    let future_reset_sec = now_sec + 3 * 86_400;
    let expires_sec = now_sec + 240;
    let expected_at_ms = (expires_sec - 300) * 1_000;
    let mut last_line = String::new();
    for req_count in [1u64, 2u64] {
        let payload = serde_json::json!({
            "version": "2.1.260",
            "session_id": session_id,
            "model": { "display_name": model },
            "prompt_cache": {
                "requests": req_count,
                "ttl": "5m",
                "expires_at": expires_sec
            },
            "rate_limits": {
                "seven_day": {
                    "used_percentage": percent,
                    "resets_at": future_reset_sec
                }
            }
        });
        let mut hook = Command::new(ccquota_bin());
        configure_cmd(&mut hook, env);
        hook.arg("statusline")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = hook.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(serde_json::to_string(&payload).unwrap().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(0));
        last_line = String::from_utf8_lossy(&out.stdout).into_owned();
    }
    (last_line, expected_at_ms)
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[test]
fn watch_piggybacks_on_running_serve_bypassing_proxy_falls_back_when_absent_and_serve_exits_zero_on_sigint(
) {
    let tmp = tempfile::tempdir().unwrap();
    let env = setup_sandbox(tmp.path());
    let _ = seed_statusline_report(&env, "watch-sess", "Sonnet", 54.0);

    let port = free_port();
    let mut serve_cmd = Command::new(ccquota_bin());
    configure_cmd(&mut serve_cmd, &env);
    serve_cmd
        .arg("serve")
        .env("PORT", port.to_string())
        .env("CCQUOTA_STATUSLINE", "off")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut serve_child = ChildGuard(Some(serve_cmd.spawn().unwrap()));

    let mut serve_stdout = BufReader::new(serve_child.0.as_mut().unwrap().stdout.take().unwrap());
    let mut banner = String::new();
    serve_stdout.read_line(&mut banner).unwrap();
    assert!(
        banner.contains(&format!("ccquota serving on http://127.0.0.1:{port}")),
        "banner={banner}"
    );

    let mut watch_cmd = Command::new(ccquota_bin());
    configure_cmd(&mut watch_cmd, &env);
    watch_cmd
        .arg("watch")
        .env("PORT", port.to_string())
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut watch_child = ChildGuard(Some(watch_cmd.spawn().unwrap()));
    let mut watch_stdout = BufReader::new(watch_child.0.as_mut().unwrap().stdout.take().unwrap());

    let mut line1 = String::new();
    let mut line2 = String::new();
    watch_stdout.read_line(&mut line1).unwrap();
    watch_stdout.read_line(&mut line2).unwrap();
    assert_eq!(
        line1.trim(),
        format!("following http://127.0.0.1:{port} — no second poller started")
    );
    assert!(
        line2.contains(" │ ") && line2.contains("weekly  54%"),
        "unexpected watch reading line: {line2}"
    );

    let sig_start = Instant::now();
    let mut srv = serve_child.0.take().unwrap();
    unsafe {
        libc::kill(srv.id() as libc::pid_t, libc::SIGINT);
    }
    let srv_status = srv.wait().unwrap();
    assert!(
        sig_start.elapsed() < Duration::from_secs(2),
        "serve SIGINT shutdown took {:?}",
        sig_start.elapsed()
    );
    assert_eq!(srv_status.code(), Some(0));

    let mut closed_line = String::new();
    watch_stdout.read_line(&mut closed_line).unwrap();
    assert_eq!(closed_line.trim(), "feed closed — the server stopped");
    let watch_status = watch_child.0.take().unwrap().wait().unwrap();
    assert_eq!(watch_status.code(), Some(0));

    let unused_port = free_port();
    let mut fallback_cmd = Command::new(ccquota_bin());
    configure_cmd(&mut fallback_cmd, &env);
    fallback_cmd
        .arg("watch")
        .env("PORT", unused_port.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut fallback_child = ChildGuard(Some(fallback_cmd.spawn().unwrap()));
    let mut fb_stdout = BufReader::new(fallback_child.0.as_mut().unwrap().stdout.take().unwrap());
    let mut fb_line = String::new();
    fb_stdout.read_line(&mut fb_line).unwrap();
    assert!(
        !fb_line.contains("following http://"),
        "fallback watch must not claim an active server: {fb_line}"
    );
    assert!(
        fb_line.contains(" │ ") && fb_line.contains("weekly  54%"),
        "unexpected fallback watch line: {fb_line}"
    );

    let mut fb = fallback_child.0.take().unwrap();
    unsafe {
        libc::kill(fb.id() as libc::pid_t, libc::SIGTERM);
    }
    assert_eq!(fb.wait().unwrap().code(), Some(0));
}

#[test]
fn cli_backend_flag_and_env_select_provider_and_reject_invalid_values() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let env = setup_sandbox(tmp.path());

    let fake_agy = tmp.path().join("fake-agy");
    let reset = chrono::Utc::now() + chrono::Duration::days(3);
    let payload = serde_json::json!({
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [{ "id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.85, "reset_time": reset.to_rfc3339() }]
                    },
                    {
                        "name": "Claude and GPT models",
                        "buckets": [{ "id": "3p-weekly", "window": "weekly", "remaining_fraction": 0.60, "reset_time": reset.to_rfc3339() }]
                    }
                ]
            }
        }
    });
    std::fs::write(
        &fake_agy,
        format!("#!/bin/sh\ncat <<'EOF'\n{payload}\nEOF\n"),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&fake_agy).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fake_agy, perms).unwrap();

    for args in [
        vec!["json", "--backend", "agy"],
        vec!["--backend=agy", "json"],
    ] {
        let mut cmd = Command::new(ccquota_bin());
        configure_cmd(&mut cmd, &env);
        cmd.env("CCQUOTA_AGY_BIN", &fake_agy).args(&args);
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(0), "args={args:?}");
        let j: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(j["plan"]["subscriptionType"], "antigravity");
        assert_eq!(j["limits"][1]["percent"], 15.0);
        assert_eq!(j["limits"][2]["key"], "claude_gpt");
        assert_eq!(j["limits"][2]["percent"], 40.0);
    }

    let mut env_cmd = Command::new(ccquota_bin());
    configure_cmd(&mut env_cmd, &env);
    env_cmd
        .env("CCQUOTA_BACKEND", "agy")
        .env("CCQUOTA_AGY_BIN", &fake_agy)
        .arg("json");
    let env_out = env_cmd.output().unwrap();
    assert_eq!(env_out.status.code(), Some(0));
    let env_j: Value = serde_json::from_slice(&env_out.stdout).unwrap();
    assert_eq!(env_j["plan"]["subscriptionType"], "antigravity");

    let mut bad = Command::new(ccquota_bin());
    configure_cmd(&mut bad, &env);
    bad.args(["json", "--backend", "unknown-provider"]);
    let bad_out = bad.output().unwrap();
    assert_eq!(bad_out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_out.stderr).contains("unknown backend"));

    let mut missing = Command::new(ccquota_bin());
    configure_cmd(&mut missing, &env);
    missing.args(["json", "--backend"]);
    let missing_out = missing.output().unwrap();
    assert_eq!(missing_out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing_out.stderr).contains("--backend requires a value"));
}
