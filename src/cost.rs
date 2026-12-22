use std::ffi::OsString;

use serde::{Deserialize, Serialize};

use crate::types::PublicError;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelCost {
    pub name: String,
    pub cost: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostPayload {
    pub fetched_at: String,
    pub seven_day_total: f64,
    pub models: Vec<ModelCost>,
    pub stale: bool,
    pub error: Option<PublicError>,
}

pub struct CostBridge {
    _bin: OsString,
}

impl CostBridge {
    pub fn new(bin: impl Into<OsString>) -> Self {
        Self { _bin: bin.into() }
    }

    pub async fn get_cost(&self) -> CostPayload {
        unimplemented!()
    }

    pub async fn stop(&self) {
        unimplemented!()
    }
}
