use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub struct Env {
    pub home: PathBuf,
    pub cwd: PathBuf,
    pub xdg_cache_home: Option<PathBuf>,
    pub xdg_state_home: Option<PathBuf>,
    pub claude_config_dir: Option<PathBuf>,
    pub ccquota_credentials_path: Option<PathBuf>,
    pub ccquota_statusline: Option<String>,
    pub ccquota_update: Option<String>,
    pub ccquota_interval_ms: Option<u64>,
    pub ccquota_raw: bool,
    pub ccquota_public_dir: Option<PathBuf>,
    pub ccquota_backend: Option<String>,
    pub agy_bin: Option<PathBuf>,
    pub codex_bin: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub antigravity_app_data_dir: Option<PathBuf>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub path_var: Option<OsString>,
    pub argv0: Option<PathBuf>,
}

impl Env {
    pub fn from_process() -> Self {
        Self {
            home: non_empty_path_var("HOME")
                .or_else(system_home)
                .unwrap_or_default(),
            cwd: std::env::current_dir().unwrap_or_default(),
            xdg_cache_home: non_empty_path_var("XDG_CACHE_HOME"),
            xdg_state_home: non_empty_path_var("XDG_STATE_HOME"),
            claude_config_dir: non_empty_path_var("CLAUDE_CONFIG_DIR"),
            ccquota_credentials_path: non_empty_path_var("CCQUOTA_CREDENTIALS_PATH"),
            ccquota_statusline: non_empty_string_var("CCQUOTA_STATUSLINE"),
            ccquota_update: non_empty_string_var("CCQUOTA_UPDATE"),
            ccquota_interval_ms: non_empty_string_var("CCQUOTA_INTERVAL_MS")
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&v| v > 0),
            ccquota_raw: std::env::var("CCQUOTA_RAW").as_deref() == Ok("1"),
            ccquota_public_dir: non_empty_path_var("CCQUOTA_PUBLIC_DIR"),
            ccquota_backend: non_empty_string_var("CCQUOTA_BACKEND"),
            agy_bin: non_empty_path_var("CCQUOTA_AGY_BIN")
                .or_else(|| non_empty_path_var("MACOORD_AGY")),
            codex_bin: non_empty_path_var("CCQUOTA_CODEX_BIN")
                .or_else(|| non_empty_path_var("MACOORD_CODEX")),
            codex_home: non_empty_path_var("CODEX_HOME"),
            antigravity_app_data_dir: non_empty_path_var("ANTIGRAVITY_APP_DATA_DIR"),
            port: non_empty_string_var("PORT")
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|&v| v > 0),
            user: non_empty_string_var("USER"),
            path_var: std::env::var_os("PATH"),
            argv0: std::env::args_os()
                .next()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
        }
    }
}

pub fn cache_dir(env: &Env) -> PathBuf {
    base_or(env.xdg_cache_home.as_deref(), || env.home.join(".cache")).join("ccusageviz")
}

pub fn state_dir(env: &Env) -> PathBuf {
    base_or(env.xdg_state_home.as_deref(), || {
        env.home.join(".local").join("state")
    })
    .join("ccusageviz")
}

pub fn claude_dir(env: &Env) -> PathBuf {
    base_or(env.claude_config_dir.as_deref(), || {
        env.home.join(".claude")
    })
}

pub fn codex_dir(env: &Env) -> PathBuf {
    base_or(env.codex_home.as_deref(), || env.home.join(".codex"))
}

pub fn antigravity_dir(env: &Env) -> PathBuf {
    base_or(env.antigravity_app_data_dir.as_deref(), || {
        env.home.join(".gemini").join("antigravity-cli")
    })
}

pub fn resolve_binary(env: &Env, override_bin: Option<&Path>, default_name: &str) -> PathBuf {
    if let Some(bin) = override_bin.filter(|p| !p.as_os_str().is_empty()) {
        return bin.to_path_buf();
    }
    if env.path_var == std::env::var_os("PATH") {
        return PathBuf::from(default_name);
    }
    if let Some(ref path_var) = env.path_var {
        for dir in std::env::split_paths(path_var) {
            let candidate = dir.join(default_name);
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }
    PathBuf::from(format!("/nonexistent-{default_name}-bin"))
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

pub fn settled_path(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(real) = std::fs::canonicalize(cur) {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) if parent != cur => {
                rest.push(name.to_os_string());
                cur = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
            }
            _ => return path.to_path_buf(),
        }
    }
}

pub fn sha256_prefix(input: &str, hex_len: usize) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let encoded = hex::encode(digest);
    encoded[..hex_len.min(encoded.len())].to_string()
}

pub(crate) fn lexical_resolve(cwd: &Path, path: &Path) -> PathBuf {
    let combined = if path.is_absolute() || cwd.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut out = PathBuf::new();
    for comp in combined.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn base_or(configured: Option<&Path>, fallback: impl FnOnce() -> PathBuf) -> PathBuf {
    configured
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(fallback)
}

fn non_empty_path_var(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn non_empty_string_var(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

#[cfg(unix)]
fn system_home() -> Option<PathBuf> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;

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
        if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
            return None;
        }
        let bytes = CStr::from_ptr(pwd.pw_dir).to_bytes();
        if bytes.is_empty() {
            return None;
        }
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
}

#[cfg(not(unix))]
fn system_home() -> Option<PathBuf> {
    non_empty_path_var("USERPROFILE")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_xdg_and_claude_dirs_follow_defaults_and_overrides() {
        let base = Env {
            home: PathBuf::from("/home/alice"),
            ..Env::default()
        };
        assert_eq!(
            cache_dir(&base),
            PathBuf::from("/home/alice/.cache/ccusageviz")
        );
        assert_eq!(
            state_dir(&base),
            PathBuf::from("/home/alice/.local/state/ccusageviz")
        );
        assert_eq!(claude_dir(&base), PathBuf::from("/home/alice/.claude"));

        let empty_overrides = Env {
            home: PathBuf::from("/home/alice"),
            xdg_cache_home: Some(PathBuf::new()),
            xdg_state_home: Some(PathBuf::new()),
            claude_config_dir: Some(PathBuf::new()),
            ..Env::default()
        };
        assert_eq!(
            cache_dir(&empty_overrides),
            PathBuf::from("/home/alice/.cache/ccusageviz")
        );
        assert_eq!(
            state_dir(&empty_overrides),
            PathBuf::from("/home/alice/.local/state/ccusageviz")
        );
        assert_eq!(
            claude_dir(&empty_overrides),
            PathBuf::from("/home/alice/.claude")
        );

        let custom = Env {
            home: PathBuf::from("/home/alice"),
            xdg_cache_home: Some(PathBuf::from("/custom/cache")),
            xdg_state_home: Some(PathBuf::from("/custom/state")),
            claude_config_dir: Some(PathBuf::from("/custom/claude")),
            ..Env::default()
        };
        assert_eq!(
            cache_dir(&custom),
            PathBuf::from("/custom/cache/ccusageviz")
        );
        assert_eq!(
            state_dir(&custom),
            PathBuf::from("/custom/state/ccusageviz")
        );
        assert_eq!(claude_dir(&custom), PathBuf::from("/custom/claude"));
    }

    #[test]
    fn settled_path_resolves_existing_symlinked_ancestors_for_missing_leaf() {
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real-dir");
        std::fs::create_dir_all(&real_dir).unwrap();
        let linked_dir = tmp.path().join("linked-dir");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, &linked_dir).unwrap();

        let missing_via_link = linked_dir.join("nested").join("later.json");
        let expected = std::fs::canonicalize(&real_dir)
            .unwrap()
            .join("nested")
            .join("later.json");
        assert_eq!(settled_path(&missing_via_link), expected);

        std::fs::create_dir_all(real_dir.join("nested")).unwrap();
        std::fs::write(real_dir.join("nested").join("later.json"), "{}").unwrap();
        assert_eq!(settled_path(&missing_via_link), expected);
    }

    #[test]
    fn sha256_prefix_truncates_and_clamps_to_digest_length() {
        assert_eq!(sha256_prefix("abc", 12), "ba7816bf8f01");
        assert_eq!(sha256_prefix("abc", 0), "");
        assert_eq!(sha256_prefix("abc", 100).len(), 64);
    }
}
