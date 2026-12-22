use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::watch;

use crate::assets::{AssetSource, AssetStore};
use crate::cost::CostBridge;
use crate::paths::Env;
use crate::poller::QuotaPoller;

pub struct ServerConfig {
    pub env: Env,
    pub host: IpAddr,
    pub port: u16,
    pub public_source: AssetSource,
    pub git_root: Option<PathBuf>,
}

pub struct QuotaServerHandle {
    pub addr: SocketAddr,
    pub url: String,
    pub following_upstream: Option<String>,
    pub following_active: bool,
}

impl QuotaServerHandle {
    pub fn set_page(&self, id: String) {
        let _ = id;
        unimplemented!()
    }

    pub async fn shutdown(self) {
        unimplemented!()
    }
}

pub fn build_router(
    poller: Arc<QuotaPoller>,
    assets: Arc<AssetStore>,
    cost: Arc<CostBridge>,
    page_tx: watch::Sender<Option<String>>,
) -> axum::Router {
    let _ = (poller, assets, cost, page_tx);
    unimplemented!()
}

pub async fn serve(
    cfg: ServerConfig,
    poller: Arc<QuotaPoller>,
    cost: Arc<CostBridge>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> io::Result<QuotaServerHandle> {
    let _ = (cfg, poller, cost, log);
    unimplemented!()
}
