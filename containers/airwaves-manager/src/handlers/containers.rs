use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;

use crate::ports::{ConfigPort, DockerPort};
use crate::{AppError, AppState};

pub async fn list(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::domain::ContainerInfo>>, AppError> {
    let containers = state.docker.list_containers().await?;
    Ok(Json(containers))
}

/// Live CPU/memory usage for all running containers.
pub async fn stats(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::domain::ContainerStats>>, AppError> {
    let stats = state.docker.container_stats().await?;
    Ok(Json(stats))
}

/// An app that gave its radio to another app would open it again. Restarting
/// a stopped container starts it too.
async fn check_can_start(state: &AppState, id: &str) -> Result<(), AppError> {
    if let Ok(config) = state.config.read_config().await {
        let app_id = id.strip_prefix("airwaves-").unwrap_or(id);
        if let Some(why) = crate::xng_radios::start_blocked(&config, app_id) {
            return Err(AppError::BadRequest(why));
        }
    }
    Ok(())
}

pub async fn start(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _route_edit = crate::routes::EDIT.lock().await;
    check_can_start(&state, &id).await?;
    state.docker.start_container(&id).await?;
    Ok(Json(serde_json::json!({"status": "started", "id": id})))
}

pub async fn stop(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _route_edit = crate::routes::EDIT.lock().await;
    state.docker.stop_container(&id).await?;
    Ok(Json(serde_json::json!({"status": "stopped", "id": id})))
}

pub async fn restart(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _route_edit = crate::routes::EDIT.lock().await;
    check_can_start(&state, &id).await?;
    state.docker.restart_container(&id).await?;
    Ok(Json(serde_json::json!({"status": "restarted", "id": id})))
}

#[derive(Deserialize)]
pub struct LogsQuery {
    #[serde(default = "default_tail")]
    tail: usize,
}

fn default_tail() -> usize {
    100
}

pub async fn logs(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let logs = state.docker.get_logs(&id, query.tail).await?;
    let logs = super::config::LogFilter::new(&state.config.read_config().await?).filter(&logs);
    Ok(Json(serde_json::json!({"id": id, "logs": logs})))
}
