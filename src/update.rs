use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitVersion {
    pub page: Option<String>,
    pub server: String,
    pub manifest: Option<String>,
}

pub struct UpdateConfig {
    pub root: PathBuf,
    pub fetch_ms: u64,
    pub check_ms: u64,
}

pub struct UpdateHandle {
    pub upstream: Option<String>,
}

impl UpdateHandle {
    pub fn version(&self) -> Option<GitVersion> {
        unimplemented!()
    }

    pub async fn stop(&self) {
        unimplemented!()
    }
}

pub async fn follow<F>(
    cfg: UpdateConfig,
    on_version: F,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> Option<UpdateHandle>
where
    F: Fn(GitVersion, GitVersion) + Send + Sync + 'static,
{
    let _ = (cfg, on_version, log);
    unimplemented!()
}
