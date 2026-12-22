use std::fs::{self, File};
use std::io::{self, Cursor, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use ccquota::credentials::{account_key, poll_account_key};
use ccquota::paths::{cache_dir, claude_dir, sha256_prefix, state_dir, Env};
use ccquota::statusline::{
    ensure_status_line, read_report, record_reading, report_path, report_prefix, run_statusline,
    EnsureResult, StatusLineOutcome, FRESH_MS,
};
use ccquota::types::{format_iso_ms, Report, ReportLimit, ReportLimits};
use serde_json::{json, Value};

fn sandbox_env(root: &Path) -> Env {
    let home = root.join("home");
    let cache = root.join("cache");
    let state = root.join("state");
    let claude = home.join(".claude");
    fs::create_dir_all(&claude).unwrap();
    Env {
        home,
        cwd: root.to_path_buf(),
        xdg_cache_home: Some(cache),
        xdg_state_home: Some(state),
        ..Env::default()
    }
}

fn limits_with_weekly(percent: f64, resets_at: Option<&str>) -> ReportLimits {
    ReportLimits {
        session: None,
        weekly: Some(ReportLimit {
            percent,
            resets_at: resets_at.map(str::to_owned),
            fell: None,
        }),
    }
}

#[cfg(unix)]
fn pipe_pair() -> (File, File) {
    use std::os::unix::io::FromRawFd;
    let mut fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
}

#[test]
fn report_paths_scope_by_account_and_hash_session_id() {
    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());

    assert_eq!(report_prefix("acct12345678"), "statusline-acct12345678-");

    let expected_hash = sha256_prefix("session-xyz", 12);
    assert_eq!(
        report_path(&env, "acct12345678", Some("session-xyz")),
        cache_dir(&env).join(format!("statusline-acct12345678-{expected_hash}.json"))
    );
    assert_eq!(
        report_path(&env, "acct12345678", None),
        cache_dir(&env).join("statusline-acct12345678-nosession.json")
    );
    assert_eq!(
        report_path(&env, "acct12345678", Some("")),
        cache_dir(&env).join("statusline-acct12345678-nosession.json")
    );
}

#[test]
fn read_report_validates_schema_and_sanitizes_partial_or_foreign_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("report.json");

    assert_eq!(read_report(&path), None);

    for invalid in [
        "{torn",
        r#"{"v":1,"at":100,"limits":{"weekly":{"percent":10}}}"#,
        r#"{"v":2,"at":"bad","limits":{"weekly":{"percent":10}}}"#,
        r#"{"v":2,"at":100,"limits":{}}"#,
        r#"{"v":2,"at":100,"limits":{"weekly":{"percent":-1}}}"#,
    ] {
        fs::write(&path, invalid).unwrap();
        assert_eq!(read_report(&path), None, "expected None for {invalid}");
    }

    fs::write(
        &path,
        json!({
            "v": 2,
            "at": 1_750_000_000_000i64,
            "mark": 999,
            "limits": {
                "session": { "percent": -4, "resetsAt": "2026-01-01T00:00:00.000Z" },
                "weekly": { "percent": 42.5, "resetsAt": "not-an-iso-date", "fell": false }
            }
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(
        read_report(&path),
        Some(Report {
            v: 2,
            at: 1_750_000_000_000,
            limits: ReportLimits {
                session: None,
                weekly: Some(ReportLimit {
                    percent: 42.5,
                    resets_at: None,
                    fell: None,
                }),
            },
            mark: None,
        })
    );
}

#[test]
fn record_reading_handles_baseline_marks_expiry_ttl_429_hit_and_falls() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("cache").join("statusline-a-s.json");
    let now = 1_700_000_500_000i64;
    let reset = "2023-11-20T00:00:00.000Z";

    let first_input = json!({
        "version": "2.1.260",
        "prompt_cache": {
            "requests": 1,
            "cache_write_tokens": 340,
            "ttl": "5m",
            "expires_at": (now / 1000) + 290
        }
    });
    assert!(!record_reading(
        &path,
        &first_input,
        &limits_with_weekly(40.0, Some(reset)),
        now,
    ));
    let baseline = read_report(&path).unwrap();
    assert_eq!(baseline.at, 0);
    assert_eq!(baseline.mark.as_deref(), Some("r1:340"));

    assert!(!record_reading(
        &path,
        &first_input,
        &limits_with_weekly(40.0, Some(reset)),
        now + 1_000,
    ));

    let second_input = json!({
        "version": "2.1.260",
        "prompt_cache": {
            "requests": 12.0,
            "cache_write_tokens": 510.0,
            "ttl": "5m",
            "expires_at": ((now + 20_000 - 10_000 + 300_000) / 1000)
        }
    });
    assert!(record_reading(
        &path,
        &second_input,
        &limits_with_weekly(41.6, Some(reset)),
        now + 20_000,
    ));
    let second = read_report(&path).unwrap();
    assert_eq!(second.mark.as_deref(), Some("r12:510"));
    assert_eq!(second.at, now + 10_000);
    assert_eq!(second.limits.weekly.as_ref().unwrap().fell, None);

    let stale_reply = json!({
        "prompt_cache": {
            "requests": 13,
            "ttl": "1h",
            "expires_at": ((now - FRESH_MS - 5_000 + 3_600_000) / 1000)
        }
    });
    assert!(!record_reading(
        &path,
        &stale_reply,
        &limits_with_weekly(41.0, Some(reset)),
        now,
    ));
    let stale_saved = read_report(&path).unwrap();
    assert_eq!(stale_saved.mark.as_deref(), Some("r13"));
    assert_eq!(stale_saved.limits.weekly.as_ref().unwrap().fell, None);

    let refill_reply = json!({
        "prompt_cache": {
            "requests": 14,
            "cache_write_tokens": 0,
            "ttl": "5m",
            "expires_at": ((now + 300_000) / 1000)
        }
    });
    assert!(record_reading(
        &path,
        &refill_reply,
        &limits_with_weekly(10.0, Some(reset)),
        now,
    ));
    let refilled = read_report(&path).unwrap();
    assert_eq!(refilled.mark.as_deref(), Some("r14:0"));
    assert_eq!(refilled.limits.weekly.as_ref().unwrap().fell, Some(true));

    assert!(record_reading(
        &path,
        &refill_reply,
        &limits_with_weekly(100.0, Some(reset)),
        now + 5_000,
    ));
    let capped = read_report(&path).unwrap();
    assert_eq!(capped.at, now + 5_000);
    assert_eq!(capped.mark.as_deref(), Some("r14:0"));
    assert_eq!(capped.limits.weekly.as_ref().unwrap().percent, 100.0);
    assert!(!record_reading(
        &path,
        &refill_reply,
        &limits_with_weekly(100.0, Some(reset)),
        now + 6_000,
    ));

    let files: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files, vec!["statusline-a-s.json".to_string()]);
}

#[test]
fn record_reading_supports_pre_2_1_251_api_duration_fallback_only_for_old_versions() {
    let tmp = tempfile::tempdir().unwrap();
    let legacy_path = tmp.path().join("legacy.json");
    let modern_path = tmp.path().join("modern.json");
    let now = 1_700_000_000_000i64;
    let limits = limits_with_weekly(25.0, Some("2023-11-20T00:00:00.000Z"));

    let old_1 = json!({ "version": "2.1.250", "cost": { "total_api_duration_ms": 420 } });
    let old_2 = json!({ "version": "2.1.250", "cost": { "total_api_duration_ms": 910 } });
    assert!(!record_reading(&legacy_path, &old_1, &limits, now));
    assert_eq!(
        read_report(&legacy_path).unwrap().mark.as_deref(),
        Some("a420")
    );
    assert!(record_reading(&legacy_path, &old_2, &limits, now + 1_000));
    assert_eq!(
        read_report(&legacy_path).unwrap().mark.as_deref(),
        Some("a910")
    );

    let modern = json!({ "version": "2.1.251", "cost": { "total_api_duration_ms": 910 } });
    assert!(!record_reading(&modern_path, &modern, &limits, now));
    assert_eq!(read_report(&modern_path), None);
}

#[test]
fn run_statusline_renders_middle_dot_output_files_under_session_account_and_enforces_stdin_guards() {
    let tmp = tempfile::tempdir().unwrap();
    let mut env = sandbox_env(tmp.path());
    fs::write(
        env.home.join(".claude.json"),
        json!({ "oauthAccount": { "accountUuid": "aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa" } })
            .to_string(),
    )
    .unwrap();
    let other_creds = tmp.path().join("other-profile").join("creds.json");
    fs::create_dir_all(other_creds.parent().unwrap()).unwrap();
    fs::write(&other_creds, "{}").unwrap();
    env.ccquota_credentials_path = Some(other_creds);

    let sess_acct = account_key(&env);
    let poll_acct = poll_account_key(&env);
    assert_ne!(sess_acct, poll_acct);

    let now_ms = 1_700_000_000_000i64;
    let reset_sec = (now_ms / 1000) + 5 * 86_400 + 11 * 3_600;

    for (req, pct) in [(1, 40.4_f64), (2, 41.9_f64)] {
        let payload = json!({
            "session_id": "sess-alpha",
            "version": "2.1.260",
            "model": { "display_name": "Opus 4.7\x1b\n\x7f" },
            "prompt_cache": {
                "requests": req,
                "cache_write_tokens": req * 100,
                "ttl": "5m",
                "expires_at": (now_ms / 1000) + 300
            },
            "rate_limits": {
                "seven_day": { "used_percentage": pct, "resets_at": reset_sec },
                "five_hour": { "used_percentage": 12.5, "resets_at": (now_ms / 1000) + 3_600 }
            }
        })
        .to_string();
        let mut out = Vec::new();
        run_statusline(
            &env,
            Cursor::new(payload.into_bytes()),
            false,
            &mut out,
            now_ms,
        );
        let expected_pct = pct.floor() as i64;
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("Opus 4.7 · week {expected_pct}% · 5d 11h left\n")
        );
    }

    let filed_path = report_path(&env, &sess_acct, Some("sess-alpha"));
    let saved = read_report(&filed_path).unwrap();
    assert_eq!(saved.at, now_ms);
    assert_eq!(saved.mark.as_deref(), Some("r2:200"));
    assert_eq!(saved.limits.weekly.as_ref().unwrap().percent, 41.9);
    assert_eq!(
        saved.limits.weekly.as_ref().unwrap().resets_at.as_deref(),
        Some(format_iso_ms(reset_sec * 1000).as_str())
    );
    assert!(!report_path(&env, &poll_acct, Some("sess-alpha")).exists());

    struct PanicReader;
    impl io::Read for PanicReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            panic!("TTY stdin must not be read");
        }
    }
    let mut tty_out = Vec::new();
    run_statusline(&env, PanicReader, true, &mut tty_out, now_ms);
    assert_eq!(String::from_utf8(tty_out).unwrap(), "\n");

    #[cfg(unix)]
    {
        let (reader, mut writer) = pipe_pair();
        let writer_handle = std::thread::spawn(move || {
            let chunk = vec![b' '; 65_536];
            for _ in 0..20 {
                if writer.write_all(&chunk).is_err() {
                    break;
                }
            }
            writer
        });
        let started = Instant::now();
        let mut big_out = Vec::new();
        run_statusline(&env, reader, false, &mut big_out, now_ms);
        assert!(started.elapsed() < Duration::from_millis(800));
        assert_eq!(String::from_utf8(big_out).unwrap(), "\n");
        drop(writer_handle.join().unwrap());
    }

    #[cfg(unix)]
    {
        let (reader, mut writer) = pipe_pair();
        writer
            .write_all(br#"{"model":{"display_name":"Haiku 4.5"}}"#)
            .unwrap();
        writer.flush().unwrap();
        let started = Instant::now();
        let mut slow_out = Vec::new();
        run_statusline(&env, reader, false, &mut slow_out, now_ms);
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(1_800));
        assert!(elapsed < Duration::from_millis(3_500));
        assert_eq!(String::from_utf8(slow_out).unwrap(), "Haiku 4.5\n");
        drop(writer);
    }
}

#[test]
fn ensure_status_line_lifecycle_legacy_upgrade_removal_memory_and_hooks_off() {
    let tmp = tempfile::tempdir().unwrap();
    let mut env = sandbox_env(tmp.path());
    let exe_a = Path::new("/opt/bin/ccquota");
    let exe_b = Path::new("/usr/local/bin/ccquota");

    for val in ["off", "OFF", "0", "false", "No"] {
        let mut off_env = env.clone();
        off_env.ccquota_statusline = Some(val.to_string());
        assert_eq!(
            ensure_status_line(&off_env, exe_a, false),
            EnsureResult {
                outcome: StatusLineOutcome::Off,
                hooks_off: false,
                code: None,
            }
        );
    }

    let mut missing_env = env.clone();
    missing_env.claude_config_dir = Some(tmp.path().join("no-such-claude"));
    assert_eq!(
        ensure_status_line(&missing_env, exe_a, false).outcome,
        StatusLineOutcome::NoClaude
    );

    let settings_file = claude_dir(&env).join("settings.json");
    fs::write(
        &settings_file,
        r#"{"theme":"dark","disableAllHooks":true}"#,
    )
    .unwrap();
    let installed = ensure_status_line(&env, exe_a, false);
    assert_eq!(
        installed,
        EnsureResult {
            outcome: StatusLineOutcome::Installed,
            hooks_off: true,
            code: None,
        }
    );
    let parsed: Value = serde_json::from_str(&fs::read_to_string(&settings_file).unwrap()).unwrap();
    assert_eq!(parsed["theme"], "dark");
    assert_eq!(parsed["statusLine"]["type"], "command");
    assert_eq!(
        parsed["statusLine"]["command"],
        format!(
            "XDG_CACHE_HOME={} /opt/bin/ccquota statusline",
            env.xdg_cache_home.as_ref().unwrap().display()
        )
    );

    assert_eq!(
        ensure_status_line(&env, exe_a, false),
        EnsureResult {
            outcome: StatusLineOutcome::Present,
            hooks_off: true,
            code: None,
        }
    );

    assert_eq!(
        ensure_status_line(&env, exe_b, false),
        EnsureResult {
            outcome: StatusLineOutcome::Updated,
            hooks_off: true,
            code: None,
        }
    );

    fs::write(
        &settings_file,
        json!({
            "statusLine": {
                "type": "command",
                "command": "XDG_CACHE_HOME=/old/cache /opt/homebrew/bin/node /repo/bin/ccquota.js statusline",
                "padding": 1
            }
        })
        .to_string(),
    )
    .unwrap();
    let upgraded = ensure_status_line(&env, exe_a, false);
    assert_eq!(
        upgraded,
        EnsureResult {
            outcome: StatusLineOutcome::Updated,
            hooks_off: false,
            code: None,
        }
    );
    let after_upgrade: Value =
        serde_json::from_str(&fs::read_to_string(&settings_file).unwrap()).unwrap();
    assert_eq!(after_upgrade["statusLine"]["padding"], 1);
    assert_eq!(
        after_upgrade["statusLine"]["command"],
        format!(
            "XDG_CACHE_HOME={} /opt/bin/ccquota statusline",
            env.xdg_cache_home.as_ref().unwrap().display()
        )
    );

    fs::write(&settings_file, r#"{"disableAllHooks":true}"#).unwrap();
    let _ = fs::remove_dir_all(env.xdg_cache_home.as_ref().unwrap());
    assert_eq!(
        ensure_status_line(&env, exe_a, false),
        EnsureResult {
            outcome: StatusLineOutcome::Removed,
            hooks_off: false,
            code: None,
        }
    );

    let canonical_settings = fs::canonicalize(&settings_file).unwrap();
    fs::remove_dir_all(state_dir(&env)).unwrap();
    fs::create_dir_all(cache_dir(&env)).unwrap();
    fs::write(
        cache_dir(&env).join("statusline-installed.json"),
        json!({ "files": [canonical_settings.to_string_lossy()] }).to_string(),
    )
    .unwrap();
    assert_eq!(
        ensure_status_line(&env, exe_a, false).outcome,
        StatusLineOutcome::Removed
    );

    assert_eq!(
        ensure_status_line(&env, exe_a, true).outcome,
        StatusLineOutcome::Installed
    );

    fs::write(
        &settings_file,
        json!({
            "disableAllHooks": true,
            "statusLine": { "type": "command", "command": "~/.claude/custom.sh" }
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(
        ensure_status_line(&env, exe_a, true),
        EnsureResult {
            outcome: StatusLineOutcome::Theirs,
            hooks_off: false,
            code: None,
        }
    );

    fs::write(
        &settings_file,
        json!({
            "disableAllHooks": true,
            "statusLine": {
                "type": "command",
                "command": "input=$(cat); printf '%s' \"$input\" | /opt/bin/ccquota statusline >/dev/null; ~/.claude/custom.sh"
            }
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(
        ensure_status_line(&env, exe_a, true),
        EnsureResult {
            outcome: StatusLineOutcome::Feeds,
            hooks_off: false,
            code: None,
        }
    );

    fs::write(&settings_file, "{not-valid-json").unwrap();
    assert_eq!(
        ensure_status_line(&env, exe_a, true).outcome,
        StatusLineOutcome::Invalid
    );
    assert_eq!(fs::read_to_string(&settings_file).unwrap(), "{not-valid-json");

    #[cfg(unix)]
    {
        fs::write(&settings_file, "{}").unwrap();
        let cellar_bin = tmp
            .path()
            .join("brew/Cellar/ccquota/0.1.0/bin/ccquota");
        let opt_bin = tmp.path().join("brew/opt/ccquota/bin/ccquota");
        fs::create_dir_all(cellar_bin.parent().unwrap()).unwrap();
        fs::create_dir_all(opt_bin.parent().unwrap()).unwrap();
        fs::write(&cellar_bin, "").unwrap();
        std::os::unix::fs::symlink(&cellar_bin, &opt_bin).unwrap();
        env.path_var = None;
        env.argv0 = None;
        assert_eq!(
            ensure_status_line(&env, &cellar_bin, true).outcome,
            StatusLineOutcome::Installed
        );
        let brew_settings: Value =
            serde_json::from_str(&fs::read_to_string(&settings_file).unwrap()).unwrap();
        let cmd = brew_settings["statusLine"]["command"].as_str().unwrap();
        assert!(
            cmd.contains("/brew/opt/ccquota/bin/ccquota statusline"),
            "unexpected command: {cmd}"
        );
    }
}

#[cfg(unix)]
#[test]
fn ensure_status_line_preserves_symlinks_modes_rejects_dangling_and_detects_cas_busy() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let env = sandbox_env(tmp.path());
    let exe = Path::new("/opt/bin/ccquota");
    let link = claude_dir(&env).join("settings.json");

    let missing_target = tmp.path().join("dotfiles").join("missing-settings.json");
    std::os::unix::fs::symlink(&missing_target, &link).unwrap();
    assert_eq!(
        ensure_status_line(&env, exe, false),
        EnsureResult {
            outcome: StatusLineOutcome::Failed,
            hooks_off: false,
            code: Some("a dangling symlink".to_string()),
        }
    );
    assert!(!missing_target.exists());
    fs::remove_file(&link).unwrap();

    let real_target = tmp.path().join("dotfiles").join("settings.json");
    fs::create_dir_all(real_target.parent().unwrap()).unwrap();
    fs::write(&real_target, "{\"editor\":\"vim\"}\n").unwrap();
    fs::set_permissions(&real_target, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&real_target, &link).unwrap();

    assert_eq!(
        ensure_status_line(&env, exe, false).outcome,
        StatusLineOutcome::Installed
    );
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    let mode = fs::metadata(&real_target).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let updated: Value = serde_json::from_str(&fs::read_to_string(&real_target).unwrap()).unwrap();
    assert_eq!(updated["editor"], "vim");
    assert!(updated["statusLine"]["command"].is_string());

    fs::remove_file(&link).unwrap();
    fs::create_dir(&link).unwrap();
    assert_eq!(
        ensure_status_line(&env, exe, true),
        EnsureResult {
            outcome: StatusLineOutcome::Failed,
            hooks_off: false,
            code: Some("EISDIR".to_string()),
        }
    );
    fs::remove_dir(&link).unwrap();

    // Wait for write_settings' .tmp sibling before opening the FIFO a second time so read #1 sees EOF.
    let fifo_cstr = std::ffi::CString::new(link.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo_cstr.as_ptr(), 0o600) }, 0);
    let fifo_path = link.clone();
    let watch_dir = claude_dir(&env);
    let feeder = std::thread::spawn(move || {
        fs::write(&fifo_path, "{}\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let saw_tmp = loop {
            let found = fs::read_dir(&watch_dir).is_ok_and(|entries| {
                entries.flatten().any(|e| {
                    let name = e.file_name();
                    let s = name.to_string_lossy();
                    s.contains(".ccquota-") && s.ends_with(".tmp")
                })
            });
            if found {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(saw_tmp, "timed out waiting for write_settings temp file");
        fs::write(&fifo_path, "{\"concurrent\":true}\n").unwrap();
    });
    assert_eq!(
        ensure_status_line(&env, exe, true),
        EnsureResult {
            outcome: StatusLineOutcome::Busy,
            hooks_off: false,
            code: None,
        }
    );
    feeder.join().unwrap();
    let leftover_tmps: Vec<_> = fs::read_dir(claude_dir(&env))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp"))
        .collect();
    assert!(leftover_tmps.is_empty());
}
