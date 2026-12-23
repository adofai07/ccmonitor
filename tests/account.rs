use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ccquota::credentials::{account_key, poll_account_key, redact};
use ccquota::fit::HISTORY_CAPACITY;
use ccquota::paths::{cache_dir, sha256_prefix, Env};
use ccquota::poller::{PollerConfig, QuotaFetcher, QuotaPoller, DEFAULT_INTERVAL_MS};
use ccquota::statusline::report_path;
use ccquota::types::{format_iso_ms, Report, ReportLimit, ReportLimits};
use ccquota::usage::{normalize, PlanInfo, Quota, UsageError};
use serde_json::{json, Value};

const UUID_A: &str = "aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa";
const UUID_B: &str = "bbbbbbbb-2222-4222-8222-bbbbbbbbbbbb";

fn write_json(path: &Path, val: &Value) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, serde_json::to_vec(val).unwrap()).unwrap();
}

fn write_text(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

struct Sandbox {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    cache_home: PathBuf,
    profile_b: PathBuf,
    loose: PathBuf,
    broken: PathBuf,
    key_a: String,
    key_b: String,
}

impl Sandbox {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let home = root.join("home");
        let cache_home = root.join("cache");
        let profile_b = root.join("profile-b");
        let loose = root.join("loose").join("credentials.json");
        let broken = root.join("broken");

        let creds = json!({
            "claudeAiOauth": {
                "accessToken": "test-token-not-a-real-one",
                "expiresAt": 1_800_000_000_000i64,
                "subscriptionType": "max",
                "rateLimitTier": "tier_B"
            }
        });

        write_json(
            &home.join(".claude.json"),
            &json!({ "oauthAccount": { "accountUuid": UUID_A } }),
        );
        write_json(&home.join(".claude").join(".credentials.json"), &creds);

        write_json(
            &profile_b.join(".claude.json"),
            &json!({ "oauthAccount": { "accountUuid": UUID_B } }),
        );
        write_json(&profile_b.join(".credentials.json"), &creds);

        write_json(&loose, &creds);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&loose, root.join("loose").join("link.json")).unwrap();

        write_text(&broken.join(".claude.json"), "{not json");
        write_json(&broken.join(".credentials.json"), &creds);

        Self {
            _tmp: tmp,
            root,
            home,
            cache_home,
            profile_b,
            loose,
            broken,
            key_a: sha256_prefix(UUID_A, 12),
            key_b: sha256_prefix(UUID_B, 12),
        }
    }

    fn base_env(&self) -> Env {
        Env {
            home: self.home.clone(),
            cwd: self.root.clone(),
            xdg_cache_home: Some(self.cache_home.clone()),
            ..Env::default()
        }
    }
}

fn is_12_lower_hex(s: &str) -> bool {
    s.len() == 12
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[test]
fn with_no_override_poller_and_session_name_the_same_account() {
    let sb = Sandbox::new();
    let env = sb.base_env();
    assert_eq!(poll_account_key(&env), sb.key_a);
    assert_eq!(account_key(&env), sb.key_a);
    assert_eq!(
        redact("test-token-not-a-real-one"),
        "test-token-n…(25 chars)"
    );
}

#[test]
fn override_takes_account_of_config_beside_it_and_session_keeps_its_own() {
    let sb = Sandbox::new();
    let env = Env {
        ccquota_credentials_path: Some(sb.profile_b.join(".credentials.json")),
        ..sb.base_env()
    };
    assert_eq!(poll_account_key(&env), sb.key_b);
    assert_eq!(account_key(&env), sb.key_a);

    let default_override = Env {
        ccquota_credentials_path: Some(sb.home.join(".claude").join(".credentials.json")),
        ..sb.base_env()
    };
    assert_eq!(poll_account_key(&default_override), sb.key_a);
}

#[cfg(unix)]
#[test]
fn linked_credentials_file_is_looked_up_beside_link_and_beside_target() {
    let sb = Sandbox::new();
    let other = sb.root.join("home-2");
    let dotfiles_creds = sb
        .root
        .join("dotfiles")
        .join("claude")
        .join(".credentials.json");
    write_json(
        &other.join(".claude.json"),
        &json!({ "oauthAccount": { "accountUuid": UUID_B } }),
    );
    write_json(
        &dotfiles_creds,
        &json!({ "claudeAiOauth": { "accessToken": "tok" } }),
    );
    fs::create_dir_all(other.join(".claude")).unwrap();
    let linked = other.join(".claude").join(".credentials.json");
    std::os::unix::fs::symlink(&dotfiles_creds, &linked).unwrap();

    let env = Env {
        ccquota_credentials_path: Some(linked),
        ..sb.base_env()
    };
    assert_eq!(poll_account_key(&env), sb.key_b);

    let to_b = sb.root.join("loose").join("to-b.json");
    std::os::unix::fs::symlink(sb.profile_b.join(".credentials.json"), &to_b).unwrap();
    let to_b_env = Env {
        ccquota_credentials_path: Some(to_b),
        ..sb.base_env()
    };
    assert_eq!(poll_account_key(&to_b_env), sb.key_b);
}

#[test]
fn file_with_no_config_beside_it_never_guesses_claude_config_dir() {
    let sb = Sandbox::new();
    let loose_only = Env {
        ccquota_credentials_path: Some(sb.loose.clone()),
        ..sb.base_env()
    };
    let own = poll_account_key(&loose_only);

    let with_config_dir = Env {
        ccquota_credentials_path: Some(sb.loose.clone()),
        claude_config_dir: Some(sb.profile_b.clone()),
        ..sb.base_env()
    };
    assert_eq!(poll_account_key(&with_config_dir), own);
    assert_eq!(account_key(&with_config_dir), sb.key_b);
}

#[test]
fn failing_both_file_gets_stable_own_key_across_names_cwd_and_creation() {
    let sb = Sandbox::new();
    let loose_env = Env {
        ccquota_credentials_path: Some(sb.loose.clone()),
        ..sb.base_env()
    };
    let own = poll_account_key(&loose_env);
    assert!(is_12_lower_hex(&own));
    assert_ne!(own, sb.key_a);
    assert_ne!(own, sb.key_b);

    #[cfg(unix)]
    {
        let link_env = Env {
            ccquota_credentials_path: Some(sb.root.join("loose").join("link.json")),
            ..sb.base_env()
        };
        assert_eq!(poll_account_key(&link_env), own);
    }

    let relative_cwd_env = Env {
        cwd: sb.root.join("loose"),
        ccquota_credentials_path: Some(PathBuf::from("credentials.json")),
        ..sb.base_env()
    };
    assert_eq!(poll_account_key(&relative_cwd_env), own);

    #[cfg(unix)]
    {
        let real_dir = sb.root.join("real-dir");
        let linked_dir = sb.root.join("linked-dir");
        fs::create_dir_all(&real_dir).unwrap();
        std::os::unix::fs::symlink(&real_dir, &linked_dir).unwrap();

        let later_env = Env {
            ccquota_credentials_path: Some(linked_dir.join("later.json")),
            ..sb.base_env()
        };
        let early = poll_account_key(&later_env);
        write_json(&real_dir.join("later.json"), &json!({}));
        assert_eq!(poll_account_key(&later_env), early);
    }

    let broken_override = Env {
        ccquota_credentials_path: Some(sb.broken.join(".credentials.json")),
        ..sb.base_env()
    };
    assert!(is_12_lower_hex(&poll_account_key(&broken_override)));

    let nowhere_override = Env {
        ccquota_credentials_path: Some(sb.root.join("nowhere").join("credentials.json")),
        ..sb.base_env()
    };
    assert!(is_12_lower_hex(&poll_account_key(&nowhere_override)));

    let broken_config_dir = Env {
        claude_config_dir: Some(sb.broken.clone()),
        ..sb.base_env()
    };
    assert_eq!(poll_account_key(&broken_config_dir), "default");
}

struct StaticFetcher {
    quota: Quota,
}

#[async_trait::async_trait]
impl QuotaFetcher for StaticFetcher {
    async fn fetch(&self, _env: &Env) -> Result<Quota, UsageError> {
        Ok(self.quota.clone())
    }
}

#[tokio::test]
async fn session_on_configs_account_does_not_land_on_overrides_poller_page() {
    let sb = Sandbox::new();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let reset = format_iso_ms(now_ms + 3 * 86_400_000);

    let env = Env {
        ccquota_credentials_path: Some(sb.profile_b.join(".credentials.json")),
        ..sb.base_env()
    };
    let quota_b = normalize(
        Some(&json!({
            "five_hour": { "utilization": 5.0, "resets_at": reset },
            "seven_day": { "utilization": 20.0, "resets_at": reset }
        })),
        PlanInfo::default(),
        false,
        now_ms,
    );

    let poller = QuotaPoller::new(
        PollerConfig {
            env: env.clone(),
            interval_ms: DEFAULT_INTERVAL_MS,
            capacity: HISTORY_CAPACITY,
        },
        Arc::new(StaticFetcher { quota: quota_b }),
    );
    poller.tick_once().await;

    let report_a = Report {
        v: 2,
        at: now_ms,
        mark: Some("m1".to_string()),
        limits: ReportLimits {
            weekly: Some(ReportLimit {
                percent: 63.4,
                resets_at: Some(reset.clone()),
                fell: None,
            }),
            session: Some(ReportLimit {
                percent: 40.0,
                resets_at: Some(reset),
                fell: None,
            }),
        },
    };
    let report_file = report_path(&env, &account_key(&env), Some("a-session-on-profile-a"));
    write_json(&report_file, &serde_json::to_value(&report_a).unwrap());

    poller.check_report(now_ms);
    let snapshot = poller.snapshot(now_ms);
    let weekly = snapshot
        .quota
        .limits
        .iter()
        .find(|l| l.key == "weekly")
        .unwrap();
    assert_eq!(weekly.percent, Some(20.0));
    assert_eq!(snapshot.source.as_deref(), Some("poll"));
    assert_eq!(poller.account(), sb.key_b);
    assert!(cache_dir(&env)
        .join(format!("history-{}.jsonl", sb.key_b))
        .exists());
}
