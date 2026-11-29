pub mod apps;
pub mod auto_update;
pub mod backups;
pub mod config;
pub mod containers;
pub mod exec;
pub mod feeds;
pub mod fleet;
pub mod forwarding;
pub mod hardware;
pub mod host;
pub mod install;
pub mod network;
pub mod proxy;
pub mod ssh;
pub mod system;
pub mod tracking;
pub mod update;
pub mod wifi;
pub mod ws_handler;

use axum::Json;
use serde_json::json;

pub async fn health() -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "service": "airwaves-manager"
    }))
}
