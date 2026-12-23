use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::paths::{claude_dir, lexical_resolve, settled_path, sha256_prefix, Env};

const KEYCHAIN_BIN: &str = "/usr/bin/security";
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
const KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(5);
const KEY_HEX_LEN: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credentials {
    pub access_token: String,
    pub expires_at: Option<i64>,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialsError {
    pub code: &'static str,
    pub message: String,
}

impl fmt::Display for CredentialsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CredentialsError {}

pub fn redact(token: &str) -> String {
    if token.is_empty() {
        return "<none>".to_string();
    }
    let prefix: String = token.chars().take(12).collect();
    let len = token.chars().count();
    format!("{prefix}…({len} chars)")
}

pub fn credentials_path(env: &Env) -> PathBuf {
    if let Some(override_path) = non_empty_path(env.ccquota_credentials_path.as_deref()) {
        if override_path.is_relative() && !env.cwd.as_os_str().is_empty() {
            return env.cwd.join(override_path);
        }
        return override_path.to_path_buf();
    }
    claude_dir(env).join(".credentials.json")
}

pub fn read_credentials(env: &Env) -> Result<Credentials, CredentialsError> {
    read_credentials_with(env, cfg!(target_os = "macos"), Path::new(KEYCHAIN_BIN))
}

pub fn account_key(env: &Env) -> String {
    let config_root = non_empty_path(env.claude_config_dir.as_deref()).unwrap_or(&env.home);
    account_in(&config_root.join(".claude.json")).unwrap_or_else(|| "default".to_string())
}

pub fn poll_account_key(env: &Env) -> String {
    let Some(override_path) = non_empty_path(env.ccquota_credentials_path.as_deref()) else {
        return account_key(env);
    };
    let given = lexical_resolve(&env.cwd, override_path);
    let settled = settled_path(&given);
    let given_dir = given.parent();
    let settled_dir = settled.parent();

    for dir in [given_dir, settled_dir].into_iter().flatten() {
        if Some(dir) == given_dir || given_dir != settled_dir {
            if let Some(key) = account_beside_dir(dir) {
                return key;
            }
        }
    }
    sha256_prefix(
        &format!("credentials file {}", settled.to_string_lossy()),
        KEY_HEX_LEN,
    )
}

fn read_credentials_with(
    env: &Env,
    is_macos: bool,
    security_bin: &Path,
) -> Result<Credentials, CredentialsError> {
    let path = credentials_path(env);
    let has_override = non_empty_path(env.ccquota_credentials_path.as_deref()).is_some();

    let (bytes, source) = match std::fs::read(&path) {
        Ok(bytes) => (bytes, path.display().to_string()),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            return Err(CredentialsError {
                code: "ENOCREDS",
                message: format!(
                    "Cannot read {} (permission denied). It should be mode 0600 and owned by you.",
                    path.display()
                ),
            });
        }
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            return Err(CredentialsError {
                code: "ENOCREDS",
                message: format!("Cannot read {}: {err}", path.display()),
            });
        }
        Err(_) => {
            if !is_macos || has_override {
                return Err(CredentialsError {
                    code: "ENOCREDS",
                    message: format!(
                        "No credentials at {}. Run `claude` and sign in.",
                        path.display()
                    ),
                });
            }
            let bytes = read_keychain(env, security_bin, KEYCHAIN_TIMEOUT)?;
            (bytes, "the login keychain".to_string())
        }
    };

    parse_credentials(&bytes, &source)
}

fn read_keychain(
    env: &Env,
    security_bin: &Path,
    timeout: Duration,
) -> Result<Vec<u8>, CredentialsError> {
    let account = env
        .user
        .as_deref()
        .filter(|u| !u.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(safe_username);

    let mut child = Command::new(security_bin)
        .args([
            "find-generic-password",
            "-a",
            &account,
            "-w",
            "-s",
            KEYCHAIN_SERVICE,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| missing_keychain_error())?;

    let stdout_handle = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let _ = io::copy(&mut err, &mut io::sink());
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break None,
        }
    };

    if let Some(h) = stderr_handle {
        let _ = h.join();
    }
    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    match status {
        Some(st) if st.success() => Ok(stdout),
        Some(st) if st.code() == Some(51) => Err(CredentialsError {
            code: "ENOCREDS",
            message: "The login keychain is locked. Run `security unlock-keychain` and retry."
                .to_string(),
        }),
        _ => Err(missing_keychain_error()),
    }
}

fn missing_keychain_error() -> CredentialsError {
    CredentialsError {
        code: "ENOCREDS",
        message: "No Claude Code credentials in the login keychain. Run `claude` and sign in."
            .to_string(),
    }
}

fn parse_credentials(bytes: &[u8], source: &str) -> Result<Credentials, CredentialsError> {
    let json: Value = serde_json::from_slice(bytes).map_err(|_| CredentialsError {
        code: "EBADCREDS",
        message: format!("{source} is not valid JSON."),
    })?;

    let oauth = json.get("claudeAiOauth");
    let access_token = oauth
        .and_then(|o| o.get("accessToken"))
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| CredentialsError {
            code: "EBADCREDS",
            message: format!("{source} has no claudeAiOauth.accessToken."),
        })?
        .to_string();

    let expires_at = oauth.and_then(|o| o.get("expiresAt")).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_f64().filter(|n| n.is_finite()).map(|n| n as i64))
    });
    let subscription_type = oauth
        .and_then(|o| o.get("subscriptionType"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let rate_limit_tier = oauth
        .and_then(|o| o.get("rateLimitTier"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    Ok(Credentials {
        access_token,
        expires_at,
        subscription_type,
        rate_limit_tier,
    })
}

fn account_beside_dir(dir: &Path) -> Option<String> {
    account_in(&dir.join(".claude.json")).or_else(|| {
        if dir.file_name() == Some(OsStr::new(".claude")) {
            dir.parent()
                .and_then(|parent| account_in(&parent.join(".claude.json")))
        } else {
            None
        }
    })
}

fn account_in(config_file: &Path) -> Option<String> {
    let bytes = std::fs::read(config_file).ok()?;
    let json: Value = serde_json::from_slice(&bytes).ok()?;
    let uuid = json
        .get("oauthAccount")
        .and_then(|o| o.get("accountUuid"))
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())?;
    Some(sha256_prefix(uuid, KEY_HEX_LEN))
}

fn non_empty_path(path: Option<&Path>) -> Option<&Path> {
    path.filter(|p| !p.as_os_str().is_empty())
}

#[cfg(unix)]
fn safe_username() -> String {
    use std::ffi::CStr;

    unsafe {
        let mut pwd = std::mem::zeroed::<libc::passwd>();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let mut buf = vec![0u8; 4096];
        let rc = libc::getpwuid_r(
            libc::getuid(),
            &mut pwd,
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
            &mut result,
        );
        if rc == 0 && !result.is_null() && !pwd.pw_name.is_null() {
            if let Ok(name) = CStr::from_ptr(pwd.pw_name).to_str() {
                if !name.is_empty() {
                    return name.to_string();
                }
            }
        }
    }
    "claude-code-user".to_string()
}

#[cfg(not(unix))]
fn safe_username() -> String {
    std::env::var("USERNAME")
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "claude-code-user".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID_A: &str = "aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa";
    const UUID_B: &str = "bbbbbbbb-2222-4222-8222-bbbbbbbbbbbb";

    #[test]
    fn redact_shows_12_char_prefix_and_length_only() {
        assert_eq!(redact(""), "<none>");
        assert_eq!(
            redact("sk-ant-oat01-secret-token-value"),
            "sk-ant-oat01…(31 chars)"
        );
        assert_eq!(redact("short"), "short…(5 chars)");
    }

    #[test]
    fn read_credentials_parses_valid_json_and_maps_file_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        let creds_file = claude.join(".credentials.json");

        let env = Env {
            home: tmp.path().to_path_buf(),
            ..Env::default()
        };

        let missing = read_credentials_with(&env, false, Path::new("/nonexistent")).unwrap_err();
        assert_eq!(missing.code, "ENOCREDS");
        assert!(missing.message.contains("No credentials at"));

        std::fs::write(&creds_file, "{broken").unwrap();
        let malformed = read_credentials(&env).unwrap_err();
        assert_eq!(malformed.code, "EBADCREDS");
        assert!(malformed.message.ends_with("is not valid JSON."));

        std::fs::write(&creds_file, r#"{"claudeAiOauth":{"accessToken":""}}"#).unwrap();
        let empty_tok = read_credentials(&env).unwrap_err();
        assert_eq!(empty_tok.code, "EBADCREDS");
        assert!(empty_tok
            .message
            .ends_with("has no claudeAiOauth.accessToken."));

        std::fs::write(
            &creds_file,
            r#"{
                "claudeAiOauth": {
                    "accessToken": "tok-123456789012345",
                    "expiresAt": 1735000000000,
                    "subscriptionType": "max",
                    "rateLimitTier": "default_claude_max_20x"
                }
            }"#,
        )
        .unwrap();
        let parsed = read_credentials(&env).unwrap();
        assert_eq!(
            parsed,
            Credentials {
                access_token: "tok-123456789012345".to_string(),
                expires_at: Some(1_735_000_000_000),
                subscription_type: Some("max".to_string()),
                rate_limit_tier: Some("default_claude_max_20x".to_string()),
            }
        );
    }

    #[cfg(unix)]
    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn macos_keychain_maps_exit_51_locked_missing_and_valid_payloads() {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env {
            home: tmp.path().join("empty-home"),
            user: Some("test-account".to_string()),
            ..Env::default()
        };

        let locked_bin = write_script(tmp.path(), "sec-locked", "exit 51");
        let locked = read_credentials_with(&env, true, &locked_bin).unwrap_err();
        assert_eq!(locked.code, "ENOCREDS");
        assert_eq!(
            locked.message,
            "The login keychain is locked. Run `security unlock-keychain` and retry."
        );

        let missing_bin = write_script(tmp.path(), "sec-missing", "exit 44");
        let missing = read_credentials_with(&env, true, &missing_bin).unwrap_err();
        assert_eq!(missing.code, "ENOCREDS");
        assert_eq!(
            missing.message,
            "No Claude Code credentials in the login keychain. Run `claude` and sign in."
        );

        let bad_json_bin = write_script(tmp.path(), "sec-bad", "printf 'not-json'");
        let bad_json = read_credentials_with(&env, true, &bad_json_bin).unwrap_err();
        assert_eq!(bad_json.code, "EBADCREDS");
        assert_eq!(bad_json.message, "the login keychain is not valid JSON.");

        let ok_bin = write_script(
            tmp.path(),
            "sec-ok",
            r#"
if [ "$1" = "find-generic-password" ] && [ "$2" = "-a" ] && [ "$3" = "test-account" ] && [ "$4" = "-w" ] && [ "$5" = "-s" ] && [ "$6" = "Claude Code-credentials" ]; then
  printf '{"claudeAiOauth":{"accessToken":"kc-token","subscriptionType":"pro"}}'
  exit 0
fi
exit 1
"#,
        );
        let creds = read_credentials_with(&env, true, &ok_bin).unwrap();
        assert_eq!(creds.access_token, "kc-token");
        assert_eq!(creds.subscription_type.as_deref(), Some("pro"));

        let env_with_override = Env {
            ccquota_credentials_path: Some(tmp.path().join("override-missing.json")),
            ..env.clone()
        };
        let suppressed = read_credentials_with(&env_with_override, true, &ok_bin).unwrap_err();
        assert_eq!(suppressed.code, "ENOCREDS");
        assert!(suppressed.message.starts_with("No credentials at "));

        let home_with_file = tmp.path().join("file-home");
        std::fs::create_dir_all(home_with_file.join(".claude")).unwrap();
        std::fs::write(
            home_with_file.join(".claude").join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"disk-wins"}}"#,
        )
        .unwrap();
        let disk_env = Env {
            home: home_with_file,
            ..env.clone()
        };
        let disk_creds = read_credentials_with(&disk_env, true, &locked_bin).unwrap();
        assert_eq!(disk_creds.access_token, "disk-wins");

        let slow_bin = write_script(tmp.path(), "sec-slow", "sleep 2; exit 0");
        let timed_out = read_keychain(&env, &slow_bin, Duration::from_millis(50)).unwrap_err();
        assert_eq!(timed_out.code, "ENOCREDS");
        assert_eq!(
            timed_out.message,
            "No Claude Code credentials in the login keychain. Run `claude` and sign in."
        );
    }

    #[test]
    fn account_and_poll_account_keys_isolate_overrides_symlinks_and_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(
            home.join(".claude.json"),
            serde_json::json!({ "oauthAccount": { "accountUuid": UUID_A } }).to_string(),
        )
        .unwrap();

        let profile_b = root.join("profile-b");
        std::fs::create_dir_all(&profile_b).unwrap();
        std::fs::write(
            profile_b.join(".claude.json"),
            serde_json::json!({ "oauthAccount": { "accountUuid": UUID_B } }).to_string(),
        )
        .unwrap();
        std::fs::write(profile_b.join(".credentials.json"), "{}").unwrap();

        let key_a = sha256_prefix(UUID_A, 12);
        let key_b = sha256_prefix(UUID_B, 12);

        let base_env = Env {
            home: home.clone(),
            cwd: root.to_path_buf(),
            ..Env::default()
        };
        assert_eq!(account_key(&base_env), key_a);
        assert_eq!(poll_account_key(&base_env), key_a);

        let override_b = Env {
            ccquota_credentials_path: Some(profile_b.join(".credentials.json")),
            ..base_env.clone()
        };
        assert_eq!(poll_account_key(&override_b), key_b);
        assert_eq!(account_key(&override_b), key_a);

        let loose_dir = root.join("loose");
        std::fs::create_dir_all(&loose_dir).unwrap();
        let loose = loose_dir.join("credentials.json");
        std::fs::write(&loose, "{}").unwrap();

        let loose_env = Env {
            ccquota_credentials_path: Some(loose.clone()),
            claude_config_dir: Some(profile_b.clone()),
            ..base_env.clone()
        };
        let own = poll_account_key(&loose_env);
        assert_eq!(own.len(), 12);
        assert_ne!(own, key_a);
        assert_ne!(own, key_b);
        assert_eq!(account_key(&loose_env), key_b);

        let rel_env = Env {
            cwd: loose_dir.clone(),
            ccquota_credentials_path: Some(PathBuf::from("credentials.json")),
            ..base_env.clone()
        };
        assert_eq!(poll_account_key(&rel_env), own);

        #[cfg(unix)]
        {
            let link = loose_dir.join("link.json");
            std::os::unix::fs::symlink(&loose, &link).unwrap();
            let link_env = Env {
                ccquota_credentials_path: Some(link),
                ..base_env
            };
            assert_eq!(poll_account_key(&link_env), own);
        }
    }
}
