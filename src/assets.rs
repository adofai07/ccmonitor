use std::path::{Path, PathBuf};

use crate::paths::Env;

pub const WEATHER_EMPTY: &str = r#"{"v":1,"models":[],"terrain":[],"files":{}}"#;

#[derive(Clone, Debug)]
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

pub struct AssetResponse {
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
    pub cache_control: Option<&'static str>,
}

pub fn resolve_public_dir(env: &Env, current_exe: &Path) -> Option<PathBuf> {
    let _ = (env, current_exe);
    unimplemented!()
}

pub struct AssetStore {
    source: AssetSource,
}

impl AssetStore {
    pub fn load(source: AssetSource) -> Self {
        Self { source }
    }

    pub fn reload_manifest(&self) {
        unimplemented!()
    }

    pub fn source(&self) -> &AssetSource {
        &self.source
    }

    pub fn get(&self, url_path: &str) -> Result<AssetResponse, AssetError> {
        let _ = url_path;
        unimplemented!()
    }
}
