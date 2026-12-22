use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::fit::{FitResult, Sample};
use crate::paths::Env;
use crate::types::PublicError;
use crate::usage::{Quota, UsageError};

pub const DEFAULT_INTERVAL_MS: u64 = 120_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSnapshot {
    #[serde(flatten)]
    pub quota: Quota,
    pub source: Option<String>,
    pub stale: bool,
    pub has_data: bool,
    pub booted_at: String,
    pub stale_since: Option<String>,
    pub stale_seconds: Option<i64>,
    pub last_error: Option<PublicError>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistorySpan {
    pub span_seconds: f64,
    pub kept_from: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPayload {
    pub samples: Vec<Sample>,
    pub interval_ms: u64,
    pub capacity: usize,
    #[serde(flatten)]
    pub span: Option<HistorySpan>,
    pub limits: Vec<FitResult>,
}

#[derive(Clone, Debug)]
pub enum PollerEvent {
    Update(QuotaSnapshot),
    Error {
        code: String,
        detail: String,
        snapshot: QuotaSnapshot,
    },
}

#[async_trait::async_trait]
pub trait QuotaFetcher: Send + Sync {
    async fn fetch(&self, env: &Env) -> Result<Quota, UsageError>;
}

pub struct HttpQuotaFetcher {
    _client: reqwest::Client,
    _url: Option<String>,
}

impl HttpQuotaFetcher {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            _client: client,
            _url: None,
        }
    }

    pub fn with_url(client: reqwest::Client, url: String) -> Self {
        Self {
            _client: client,
            _url: Some(url),
        }
    }
}

#[async_trait::async_trait]
impl QuotaFetcher for HttpQuotaFetcher {
    async fn fetch(&self, env: &Env) -> Result<Quota, UsageError> {
        let _ = env;
        unimplemented!()
    }
}

pub struct PollerConfig {
    pub env: Env,
    pub interval_ms: u64,
    pub capacity: usize,
}

pub struct QuotaPoller {
    _tx: broadcast::Sender<PollerEvent>,
}

impl QuotaPoller {
    pub fn new(config: PollerConfig, fetcher: Arc<dyn QuotaFetcher>) -> Self {
        let _ = (config, fetcher);
        unimplemented!()
    }

    pub fn start(&self) {
        unimplemented!()
    }

    pub fn stop(&self) {
        unimplemented!()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PollerEvent> {
        self._tx.subscribe()
    }

    pub fn snapshot(&self, now_ms: i64) -> QuotaSnapshot {
        let _ = now_ms;
        unimplemented!()
    }

    pub fn history(&self, now_ms: i64) -> HistoryPayload {
        let _ = now_ms;
        unimplemented!()
    }

    pub fn history_span(&self, span_seconds: f64, now_ms: i64) -> HistoryPayload {
        let _ = (span_seconds, now_ms);
        unimplemented!()
    }

    pub fn check_report(&self, now_ms: i64) {
        let _ = now_ms;
        unimplemented!()
    }

    pub async fn tick_once(&self) {
        unimplemented!()
    }

    pub fn account(&self) -> String {
        unimplemented!()
    }
}
