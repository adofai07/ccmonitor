use std::collections::HashMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use regex::Regex;
use rust_embed::RustEmbed;

use crate::paths::{lexical_resolve, settled_path, Env};

pub const WEATHER_EMPTY: &str = r#"{"v":1,"models":[],"terrain":[],"files":{}}"#;

const BASE_ASSETS: [(&str, &str); 11] = [
    ("/", "index.html"),
    ("/index.html", "index.html"),
    (
        "/fonts/SourceSerif4Variable-Roman.ttf.woff2",
        "fonts/SourceSerif4Variable-Roman.ttf.woff2",
    ),
    ("/fonts/NotoSans-Latin.woff2", "fonts/NotoSans-Latin.woff2"),
    ("/fonts/FiraCode-VF.woff2", "fonts/FiraCode-VF.woff2"),
    ("/fonts/Jersey10-Latin.woff2", "fonts/Jersey10-Latin.woff2"),
    ("/fonts/Caveat-Latin.woff2", "fonts/Caveat-Latin.woff2"),
    (
        "/fonts/B612-Regular-Latin.woff2",
        "fonts/B612-Regular-Latin.woff2",
    ),
    (
        "/fonts/B612-Bold-Latin.woff2",
        "fonts/B612-Bold-Latin.woff2",
    ),
    ("/sprites/train.png", "sprites/train.png"),
    ("/weather/wx.js", "weather/wx.js"),
];

#[derive(RustEmbed)]
#[folder = "public/"]
#[exclude = "*.md"]
#[exclude = "*LICENSE*"]
#[exclude = "*README*"]
struct EmbeddedPublic;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssetSource {
    Disk(PathBuf),
    Embedded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetError {
    BadRequest,
    Forbidden,
    NotFound,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetResponse {
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
    pub cache_control: Option<&'static str>,
}

pub fn resolve_public_dir(env: &Env, current_exe: &Path) -> Option<PathBuf> {
    // Explicit CCQUOTA_PUBLIC_DIR locks disk mode unconditionally — never falling back to embedded.
    if let Some(ref configured) = env.ccquota_public_dir {
        if !configured.as_os_str().is_empty() {
            let resolved = lexical_resolve(&env.cwd, configured);
            return Some(std::fs::canonicalize(&resolved).unwrap_or(resolved));
        }
    }

    if !current_exe.as_os_str().is_empty() {
        let exe_path = std::fs::canonicalize(current_exe)
            .unwrap_or_else(|_| lexical_resolve(&env.cwd, current_exe));
        if let Some(exe_dir) = exe_path.parent() {
            if let Some(found) = walk_exe_public(exe_dir) {
                return Some(found);
            }
        }
    }

    if !env.cwd.as_os_str().is_empty() {
        let cwd_public = env.cwd.join("public");
        if cwd_public.join("index.html").is_file() {
            return Some(std::fs::canonicalize(&cwd_public).unwrap_or(cwd_public));
        }
    }

    None
}

fn walk_exe_public(exe_dir: &Path) -> Option<PathBuf> {
    let mut crossed_target = false;
    for (depth, anc) in exe_dir.ancestors().take(6).enumerate() {
        let candidate = anc.join("public");
        let looks_like_root = depth <= 1
            || crossed_target
            || anc.join("Cargo.toml").is_file()
            || anc.join(".git").exists();
        if looks_like_root && candidate.join("index.html").is_file() {
            return Some(std::fs::canonicalize(&candidate).unwrap_or(candidate));
        }
        if anc.file_name().and_then(|n| n.to_str()) == Some("target") {
            crossed_target = true;
        }
    }
    None
}

struct Allowlist {
    entries: HashMap<String, String>,
    weather_listed: bool,
}

pub struct AssetStore {
    source: AssetSource,
    canonical_disk_root: Option<PathBuf>,
    allowlist: RwLock<Allowlist>,
}

impl AssetStore {
    pub fn load(source: AssetSource) -> Self {
        let canonical_disk_root = match source {
            AssetSource::Disk(ref dir) => {
                Some(std::fs::canonicalize(dir).unwrap_or_else(|_| settled_path(dir)))
            }
            AssetSource::Embedded => None,
        };
        let allowlist = build_allowlist(&source, canonical_disk_root.as_deref());
        Self {
            source,
            canonical_disk_root,
            allowlist: RwLock::new(allowlist),
        }
    }

    pub fn reload_manifest(&self) {
        let next = build_allowlist(&self.source, self.canonical_disk_root.as_deref());
        *self.allowlist.write().unwrap() = next;
    }

    pub fn source(&self) -> &AssetSource {
        &self.source
    }

    pub fn get(&self, url_path: &str) -> Result<AssetResponse, AssetError> {
        let pathname = url_path.split('?').next().unwrap_or(url_path);
        let rel_path = {
            let guard = self.allowlist.read().unwrap();
            match guard.entries.get(pathname) {
                Some(rel) => rel.clone(),
                None if pathname == "/weather/manifest.json" && !guard.weather_listed => {
                    return Ok(AssetResponse {
                        bytes: WEATHER_EMPTY.as_bytes().to_vec(),
                        content_type: "application/json; charset=utf-8",
                        cache_control: Some("no-cache"),
                    });
                }
                None => return Err(AssetError::NotFound),
            }
        };

        let bytes = match self.source {
            AssetSource::Disk(_) => {
                let root = self
                    .canonical_disk_root
                    .as_deref()
                    .ok_or(AssetError::NotFound)?;
                read_hardened_disk_file(root, &rel_path)?
            }
            AssetSource::Embedded => EmbeddedPublic::get(&rel_path)
                .map(|f| f.data.into_owned())
                .ok_or(AssetError::NotFound)?,
        };

        Ok(AssetResponse {
            bytes,
            content_type: content_type_for(&rel_path),
            cache_control: cache_control_for(&rel_path),
        })
    }
}

fn weather_name_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[a-z0-9_]+(/[a-z0-9_]+)*/[a-z0-9_.]+\.(glb|webp)$")
            .expect("valid WEATHER_NAME regex")
    })
}

fn build_allowlist(source: &AssetSource, canonical_disk_root: Option<&Path>) -> Allowlist {
    let mut entries = HashMap::with_capacity(BASE_ASSETS.len() + 128);
    for (route, rel) in BASE_ASSETS {
        entries.insert(route.to_string(), rel.to_string());
    }

    let manifest_bytes = match source {
        AssetSource::Disk(_) => canonical_disk_root
            .and_then(|root| read_hardened_disk_file(root, "weather/manifest.json").ok()),
        AssetSource::Embedded => {
            EmbeddedPublic::get("weather/manifest.json").map(|f| f.data.into_owned())
        }
    };

    let weather_listed = manifest_bytes
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|json| {
            let files = json.get("files")?.as_object()?;
            entries.insert(
                "/weather/manifest.json".to_string(),
                "weather/manifest.json".to_string(),
            );
            let re = weather_name_regex();
            for name in files.keys() {
                if re.is_match(name) {
                    entries.insert(format!("/weather/{name}"), format!("weather/{name}"));
                }
            }
            Some(true)
        })
        .unwrap_or(false);

    Allowlist {
        entries,
        weather_listed,
    }
}

#[cfg(unix)]
fn read_hardened_disk_file(canonical_root: &Path, rel_path: &str) -> Result<Vec<u8>, AssetError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let file_path = canonical_root.join(rel_path);
    // O_NONBLOCK prevents blocking threads if an allowlisted path was replaced with a FIFO.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&file_path)
        .map_err(classify_io_error)?;

    let info = file.metadata().map_err(classify_io_error)?;
    let real = std::fs::canonicalize(&file_path).map_err(classify_io_error)?;
    let target = std::fs::metadata(&real).map_err(classify_io_error)?;

    // Require canonical containment, identical open fd inode/dev, and nlink == 1 (blocking hardlink smuggling).
    if !real.starts_with(canonical_root)
        || target.ino() != info.ino()
        || target.dev() != info.dev()
        || info.nlink() != 1
    {
        return Err(AssetError::Forbidden);
    }
    if !info.file_type().is_file() {
        return Err(AssetError::NotFound);
    }

    let mut bytes = Vec::with_capacity(info.len() as usize);
    file.read_to_end(&mut bytes).map_err(classify_io_error)?;
    Ok(bytes)
}

#[cfg(not(unix))]
fn read_hardened_disk_file(canonical_root: &Path, rel_path: &str) -> Result<Vec<u8>, AssetError> {
    let file_path = canonical_root.join(rel_path);
    let real = std::fs::canonicalize(&file_path).map_err(classify_io_error)?;
    if !real.starts_with(canonical_root) {
        return Err(AssetError::Forbidden);
    }
    let info = std::fs::metadata(&real).map_err(classify_io_error)?;
    if !info.is_file() {
        return Err(AssetError::NotFound);
    }
    std::fs::read(&real).map_err(classify_io_error)
}

fn classify_io_error(err: io::Error) -> AssetError {
    #[cfg(unix)]
    if matches!(
        err.raw_os_error(),
        Some(libc::ELOOP) | Some(libc::ENAMETOOLONG)
    ) {
        return AssetError::BadRequest;
    }
    if err.kind() == io::ErrorKind::InvalidInput {
        return AssetError::BadRequest;
    }
    AssetError::NotFound
}

fn content_type_for(rel_path: &str) -> &'static str {
    match Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
    {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "woff2" => "font/woff2",
        "glb" => "model/gltf-binary",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

fn cache_control_for(rel_path: &str) -> Option<&'static str> {
    match Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
    {
        "woff2" => Some("max-age=86400"),
        "glb" | "webp" => Some("max-age=31536000, immutable"),
        _ if rel_path == "weather/manifest.json" || rel_path == "weather/wx.js" => {
            Some("no-cache")
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, bytes).unwrap();
    }

    #[test]
    fn resolve_public_dir_orders_env_then_exe_walk_then_cwd_and_never_falls_back_when_env_set() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        write_file(&repo, "public/index.html", b"<!doctype html>");
        let exe = repo.join("target/release/ccquota");
        write_file(exe.parent().unwrap(), "ccquota", b"bin");

        let cwd_checkout = tmp.path().join("cwd-checkout");
        write_file(&cwd_checkout, "public/index.html", b"cwd");

        let standalone_dir = tmp.path().join("standalone");
        let standalone_exe = standalone_dir.join("ccquota");
        write_file(&standalone_dir, "ccquota", b"bin");

        let missing_dir = tmp.path().join("does-not-exist");
        let env_missing = Env {
            cwd: cwd_checkout.clone(),
            ccquota_public_dir: Some(missing_dir.clone()),
            ..Env::default()
        };
        assert_eq!(resolve_public_dir(&env_missing, &exe), Some(missing_dir));

        let env_with_cwd = Env {
            cwd: cwd_checkout.clone(),
            ..Env::default()
        };
        assert_eq!(
            resolve_public_dir(&env_with_cwd, &exe),
            Some(std::fs::canonicalize(repo.join("public")).unwrap())
        );

        assert_eq!(
            resolve_public_dir(&env_with_cwd, &standalone_exe),
            Some(std::fs::canonicalize(cwd_checkout.join("public")).unwrap())
        );
        let env_empty_cwd = Env {
            cwd: standalone_dir.clone(),
            ..Env::default()
        };
        assert_eq!(resolve_public_dir(&env_empty_cwd, &standalone_exe), None);
    }

    #[cfg(unix)]
    #[test]
    fn disk_mode_enforces_nlink_one_symlink_containment_fifo_nonblock_and_eloop() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().unwrap();
        let pub_dir = tmp.path().join("public");
        write_file(&pub_dir, "index.html", b"<p>ok</p>");
        write_file(&pub_dir, "weather/wx.js", b"console.log(1);");
        let store = AssetStore::load(AssetSource::Disk(pub_dir.clone()));

        let ok = store.get("/").unwrap();
        assert_eq!(ok.bytes, b"<p>ok</p>");
        assert_eq!(ok.content_type, "text/html; charset=utf-8");
        assert_eq!(ok.cache_control, None);

        let hard_link = tmp.path().join("extra-link.html");
        std::fs::hard_link(pub_dir.join("index.html"), &hard_link).unwrap();
        assert_eq!(store.get("/"), Err(AssetError::Forbidden));
        std::fs::remove_file(&hard_link).unwrap();
        assert!(store.get("/").is_ok());

        let outside = tmp.path().join("secret.json");
        std::fs::write(&outside, b"{\"secret\":1}").unwrap();
        std::fs::remove_file(pub_dir.join("index.html")).unwrap();
        std::os::unix::fs::symlink(&outside, pub_dir.join("index.html")).unwrap();
        assert_eq!(store.get("/"), Err(AssetError::Forbidden));

        std::fs::remove_file(pub_dir.join("index.html")).unwrap();
        let loop_b = pub_dir.join("loop_b");
        std::os::unix::fs::symlink(&loop_b, pub_dir.join("index.html")).unwrap();
        std::os::unix::fs::symlink(pub_dir.join("index.html"), &loop_b).unwrap();
        assert_eq!(store.get("/"), Err(AssetError::BadRequest));
        std::fs::remove_file(&loop_b).unwrap();

        std::fs::remove_file(pub_dir.join("index.html")).unwrap();
        let fifo_c = CString::new(pub_dir.join("index.html").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        assert_eq!(store.get("/"), Err(AssetError::NotFound));
    }

    #[test]
    fn disk_manifest_degrades_to_weather_empty_filters_patterns_and_reloads_live() {
        let tmp = tempfile::tempdir().unwrap();
        let pub_dir = tmp.path().join("public");
        write_file(&pub_dir, "index.html", b"<!doctype html>");
        write_file(&pub_dir, "weather/cove/rock.webp", b"webp-bytes");
        write_file(&pub_dir, "weather/cove/pier.glb", b"glb-bytes");

        let store = AssetStore::load(AssetSource::Disk(pub_dir.clone()));
        let empty = store.get("/weather/manifest.json").unwrap();
        assert_eq!(empty.bytes, WEATHER_EMPTY.as_bytes());
        assert_eq!(empty.content_type, "application/json; charset=utf-8");
        assert_eq!(empty.cache_control, Some("no-cache"));
        assert_eq!(
            store.get("/weather/cove/rock.webp"),
            Err(AssetError::NotFound)
        );
        assert_eq!(
            store.get("/weather/island_tree_01/island_tree_01_lod2.glb"),
            Err(AssetError::NotFound)
        );

        for broken in [r#"{"v":1,"files":"#, r#"{"v":1,"files":[]}"#] {
            write_file(&pub_dir, "weather/manifest.json", broken.as_bytes());
            store.reload_manifest();
            assert_eq!(
                store.get("/weather/manifest.json").unwrap().bytes,
                WEATHER_EMPTY.as_bytes()
            );
        }

        write_file(
            &pub_dir,
            "weather/manifest.json",
            br#"{"v":1,"files":{
                "cove/rock.webp":{"bytes":10},
                "../index.html":{"bytes":1},
                "Upper/Case.webp":{"bytes":1},
                "cove/script.js":{"bytes":1},
                "top.webp":{"bytes":1}
            }}"#,
        );
        store.reload_manifest();
        let rock = store.get("/weather/cove/rock.webp?v=deadbeef").unwrap();
        assert_eq!(rock.bytes, b"webp-bytes");
        assert_eq!(rock.content_type, "image/webp");
        assert_eq!(rock.cache_control, Some("max-age=31536000, immutable"));
        assert_eq!(
            store.get("/weather/cove/pier.glb"),
            Err(AssetError::NotFound)
        );
        for rejected in [
            "/weather/../index.html",
            "/weather/Upper/Case.webp",
            "/weather/cove/script.js",
            "/weather/top.webp",
        ] {
            assert_eq!(store.get(rejected), Err(AssetError::NotFound), "{rejected}");
        }

        write_file(
            &pub_dir,
            "weather/manifest.json",
            br#"{"v":1,"files":{"cove/pier.glb":{"bytes":9}}}"#,
        );
        store.reload_manifest();
        assert_eq!(
            store.get("/weather/cove/rock.webp"),
            Err(AssetError::NotFound)
        );
        let pier = store.get("/weather/cove/pier.glb").unwrap();
        assert_eq!(pier.bytes, b"glb-bytes");
        assert_eq!(pier.content_type, "model/gltf-binary");
        assert_eq!(pier.cache_control, Some("max-age=31536000, immutable"));
    }

    #[test]
    fn embedded_mode_serves_allowlisted_assets_and_excludes_readme_and_licenses() {
        let store = AssetStore::load(AssetSource::Embedded);
        let index = store.get("/").unwrap();
        assert_eq!(index.content_type, "text/html; charset=utf-8");
        assert_eq!(index.cache_control, None);
        assert!(!index.bytes.is_empty());

        let font = store.get("/fonts/FiraCode-VF.woff2").unwrap();
        assert_eq!(font.content_type, "font/woff2");
        assert_eq!(font.cache_control, Some("max-age=86400"));

        let wx = store.get("/weather/wx.js").unwrap();
        assert_eq!(wx.content_type, "text/javascript; charset=utf-8");
        assert_eq!(wx.cache_control, Some("no-cache"));

        let manifest_resp = store.get("/weather/manifest.json").unwrap();
        assert_eq!(manifest_resp.content_type, "application/json; charset=utf-8");
        assert_eq!(manifest_resp.cache_control, Some("no-cache"));
        let parsed: serde_json::Value = serde_json::from_slice(&manifest_resp.bytes).unwrap();
        let first_file = parsed["files"]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .clone();
        assert!(store.get(&format!("/weather/{first_file}")).is_ok());

        for excluded in [
            "/weather/README.md",
            "/weather/LICENSE.txt",
            "/fonts/README.md",
            "/fonts/FiraCode-LICENSE.txt",
            "/fonts/SourceSerif4-LICENSE.md",
        ] {
            assert_eq!(store.get(excluded), Err(AssetError::NotFound), "{excluded}");
        }
        assert!(EmbeddedPublic::get("weather/README.md").is_none());
        assert!(EmbeddedPublic::get("weather/LICENSE.txt").is_none());
        assert!(EmbeddedPublic::get("fonts/FiraCode-LICENSE.txt").is_none());
    }
}
