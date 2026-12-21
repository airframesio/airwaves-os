//! Backups: local files (free, no account) and Airframes cloud backups
//! (paid plans, only when the owner linked the device), plus restore.
//!
//! Routes (under /api/v1/backups):
//! - GET    /[?refresh=true]      -> settings, job status, cloud list (when linked; reused
//!   for a minute, `refresh` asks Airframes now)
//! - PUT    /settings             -> { encryption: account|passphrase, passphrase?, schedule }
//! - POST   /cloud                -> start a manual cloud backup (runs in the background)
//! - POST   /local                -> { passphrase } -> the encrypted backup file (download)
//! - POST   /restore/local (body: the file, X-Backup-Passphrase header) -> preview
//! - POST   /restore/cloud/{id}   -> { passphrase? } -> preview
//! - POST   /restore/previous     -> preview the last local safety copy
//! - POST   /restore/apply        -> { token, confirm_station } -> safety backup, then restore
//! - DELETE /restore              -> discard a staged restore
//! - DELETE /cloud/{id}           -> remove a cloud backup

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap};
use axum::response::IntoResponse;
use axum::Json;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use crate::backup::{self, Contents, Decryption, Encryption, Manifest};
use crate::error::AppError;
use crate::ports::{ConfigPort, DockerPort, SystemPort};
use crate::AppState;

const PASSPHRASE_FILE: &str = "backup-passphrase";
const MIN_PASSPHRASE: usize = 10;
/// Largest local backup file accepted for a restore.
pub const MAX_UPLOAD: usize = 1024 * 1024 * 1024;

#[derive(Default, Clone, serde::Serialize)]
struct Job {
    running: bool,
    kind: String,
    stage: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    ok: Option<bool>,
    message: Option<String>,
    size_bytes: Option<u64>,
}

static JOB: Mutex<Job> = Mutex::const_new(Job {
    running: false,
    kind: String::new(),
    stage: String::new(),
    started_at: None,
    finished_at: None,
    ok: None,
    message: None,
    size_bytes: None,
});

/// A restore waiting for the owner's go-ahead: (token, staged backup).
static STAGED: Mutex<Option<(String, backup::Staged)>> = Mutex::const_new(None);

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// account (default) or passphrase
    pub encryption: String,
    /// Daily cloud backups (when linked and the plan allows).
    pub schedule: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            encryption: "account".into(),
            schedule: true,
        }
    }
}

fn settings_of(config: &crate::domain::AirwavesConfig) -> Settings {
    config
        .preferences
        .get("backups")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

async fn passphrase() -> Option<String> {
    tokio::fs::read_to_string(backup::config_dir().join(PASSPHRASE_FILE))
        .await
        .ok()
        .map(|s| s.trim_end_matches('\n').to_string())
        .filter(|s| !s.is_empty())
}

async fn set_job(f: impl FnOnce(&mut Job)) {
    let mut j = JOB.lock().await;
    f(&mut j);
}

async fn device_get(path: &str) -> Result<Value, AppError> {
    check_slow_down().await?;
    let token = crate::netinstall::device_token().await.ok_or_else(|| {
        AppError::BadRequest("This device is not linked to an Airframes account".into())
    })?;
    let resp = crate::airframes::http()
        .get(format!("{}{path}", crate::airframes::api_base()))
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("Airframes API unreachable: {e}")))?;
    answer(resp).await
}

async fn device_send(
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value, AppError> {
    check_slow_down().await?;
    let token = crate::netinstall::device_token().await.ok_or_else(|| {
        AppError::BadRequest("This device is not linked to an Airframes account".into())
    })?;
    let mut req = crate::airframes::http()
        .request(method, format!("{}{path}", crate::airframes::api_base()))
        .bearer_auth(&token);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("Airframes API unreachable: {e}")))?;
    answer(resp).await
}

/// How long the account's backup list is reused. The Backups page asks the
/// manager every 30 s (every 2 s during a backup); Airframes allows a device
/// 12 list calls a minute, so the page must not reach Airframes each time.
const CLOUD_TTL: Duration = Duration::from_secs(60);
/// Wait used when Airframes says "too many requests" without a Retry-After.
const DEFAULT_RETRY_AFTER: u64 = 60;

/// The last good cloud list and when it was fetched (None: out of date, but
/// still shown if Airframes can't be asked).
static CLOUD: Mutex<Option<(Option<Instant>, Value)>> = Mutex::const_new(None);
/// Until when Airframes asked this device to slow down (429).
static SLOW_DOWN: Mutex<Option<Instant>> = Mutex::const_new(None);

/// Text the Backups page shows (with a retry) when Airframes throttles.
fn rate_limited_message(secs: u64) -> String {
    format!("Airframes is busy right now. Cloud backups will try again in {secs} seconds.")
}

/// Seconds left on a 429 from Airframes, if one is in force.
async fn slow_down_left() -> Option<u64> {
    let mut until = SLOW_DOWN.lock().await;
    match *until {
        Some(t) if t > Instant::now() => Some((t - Instant::now()).as_secs().max(1)),
        Some(_) => {
            *until = None;
            None
        }
        None => None,
    }
}

/// Fails fast while Airframes asked to slow down, so retries don't extend it.
async fn check_slow_down() -> Result<(), AppError> {
    match slow_down_left().await {
        Some(secs) => Err(AppError::BadRequest(rate_limited_message(secs))),
        None => Ok(()),
    }
}

/// Mark the list out of date so the next page load shows a change at once.
async fn forget_cloud_list() {
    if let Some((at, _)) = CLOUD.lock().await.as_mut() {
        *at = None;
    }
}

/// The account's backups, reused for CLOUD_TTL unless `fresh`.
async fn cloud_list(fresh: bool) -> Result<Value, AppError> {
    if !fresh {
        if let Some((Some(at), v)) = CLOUD.lock().await.as_ref() {
            if at.elapsed() < CLOUD_TTL {
                return Ok(v.clone());
            }
        }
    }
    let v = device_get("/devices/self/backups").await?;
    *CLOUD.lock().await = Some((Some(Instant::now()), v.clone()));
    Ok(v)
}

fn retry_after_secs(headers: &reqwest::header::HeaderMap) -> u64 {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| s.clamp(1, 3600))
        .unwrap_or(DEFAULT_RETRY_AFTER)
}

async fn answer(resp: reqwest::Response) -> Result<Value, AppError> {
    let code = resp.status();
    if code == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let secs = retry_after_secs(resp.headers());
        *SLOW_DOWN.lock().await = Some(Instant::now() + Duration::from_secs(secs));
        tracing::warn!("Airframes asked this device to slow down for {secs} s (429)");
        return Err(AppError::BadRequest(rate_limited_message(secs)));
    }
    let v = resp.json::<Value>().await.unwrap_or(Value::Null);
    if code.is_success() {
        return Ok(v);
    }
    let msg = v
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or("Airframes refused the request")
        .to_string();
    Err(if code.is_client_error() {
        AppError::BadRequest(msg)
    } else {
        AppError::Internal(msg)
    })
}

/// Error text for the page, without the "Bad request:" prefix.
fn plain(e: &AppError) -> String {
    e.to_string()
        .replace("Bad request: ", "")
        .replace("Internal error: ", "")
}

/// Everything for one archive except the encryption.
async fn gather(state: &AppState, kind: &str, log_days: u32) -> Result<Contents, AppError> {
    let config = state.config.read_config().await?;
    let info = state.system.get_info().ok();
    let mut entries = tokio::task::spawn_blocking(backup::collect_files)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    if log_days > 0 {
        let since = chrono::Utc::now() - chrono::Duration::days(log_days.into());
        if let Some(j) = state.host.journal_since(since).await {
            entries.push(("logs/journal.log".into(), j.into_bytes()));
        }
        for c in state.docker.list_containers().await.unwrap_or_default() {
            let name = c.name.trim_start_matches('/').to_string();
            if !name.starts_with("airwaves") {
                continue;
            }
            let log = state
                .docker
                .logs_since(&c.id, since.timestamp(), backup::MAX_LOG_BYTES)
                .await;
            if !log.is_empty() {
                entries.push((format!("logs/containers/{name}.log"), log.into_bytes()));
            }
        }
    }
    Ok(Contents {
        manifest: Manifest {
            format: backup::FORMAT,
            created_at: chrono::Utc::now().to_rfc3339(),
            kind: kind.to_string(),
            hostname: config.device.hostname.clone(),
            os_version: info
                .as_ref()
                .map(|i| i.airwaves_version.clone())
                .unwrap_or_default(),
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            board: info
                .as_ref()
                .map(|i| i.airwaves_board.clone())
                .unwrap_or_default(),
            apps: crate::handlers::apps::recorded_app_ids(&config),
            log_days,
            ..Default::default()
        },
        entries,
    })
}

async fn build(contents: Contents, enc: Encryption) -> Result<backup::Built, AppError> {
    let dir = backup::work_dir();
    tokio::fs::create_dir_all(&dir).await?;
    let out = dir.join(format!("{}.awb", uuid::Uuid::new_v4()));
    tokio::task::spawn_blocking(move || backup::write_archive(contents, &enc, &out))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
}

/// One cloud backup: gather, encrypt, upload, complete. Returns a summary.
pub async fn cloud_backup(state: &AppState, kind: &str) -> Result<Value, AppError> {
    let list = cloud_list(false).await?;
    if list.get("available").and_then(|v| v.as_bool()) != Some(true) {
        return Err(AppError::BadRequest(
            if list.get("configured").and_then(|v| v.as_bool()) == Some(false) {
                "Airframes cloud backups are not available yet".into()
            } else {
                "Cloud backups need a paid Airframes plan".into()
            },
        ));
    }
    let log_days = list
        .pointer("/limits/logDays")
        .and_then(|v| v.as_u64())
        .unwrap_or(7) as u32;
    let config = state.config.read_config().await?;
    let settings = settings_of(&config);
    let enc = if settings.encryption == "passphrase" {
        Encryption::Passphrase(
            passphrase()
                .await
                .ok_or_else(|| AppError::BadRequest("Set the backup passphrase first".into()))?,
        )
    } else {
        Encryption::Recipient(
            list.get("recipient")
                .and_then(|r| r.as_str())
                .ok_or_else(|| AppError::Internal("Airframes sent no backup key".into()))?
                .to_string(),
        )
    };
    let encryption = if settings.encryption == "passphrase" {
        "passphrase"
    } else {
        "account"
    };
    set_job(|j| j.stage = "collecting".into()).await;
    let contents = gather(state, kind, log_days).await?;
    set_job(|j| j.stage = "compressing".into()).await;
    let built = build(contents, enc).await?;
    let result = upload(&built, kind, encryption).await;
    let _ = tokio::fs::remove_file(&built.path).await;
    let v = result?;
    set_job(|j| j.size_bytes = Some(built.size)).await;
    Ok(v)
}

async fn upload(built: &backup::Built, kind: &str, encryption: &str) -> Result<Value, AppError> {
    set_job(|j| j.stage = "uploading".into()).await;
    let started = device_send(
        reqwest::Method::POST,
        "/devices/self/backups",
        Some(json!({
            "size_bytes": built.size,
            "sha256": built.sha256,
            "kind": kind,
            "encryption": encryption,
            "manifest": built.manifest.summary(),
        })),
    )
    .await?;
    if started.get("unchanged").and_then(|v| v.as_bool()) == Some(true) {
        return Ok(json!({ "unchanged": true }));
    }
    let url = started
        .get("upload_url")
        .and_then(|u| u.as_str())
        .ok_or_else(|| AppError::Internal("Airframes sent no upload URL".into()))?;
    let id = started
        .get("backup_id")
        .and_then(|u| u.as_str())
        .unwrap_or_default()
        .to_string();
    let body = tokio::fs::read(&built.path).await?;
    let put = reqwest::Client::builder()
        .timeout(Duration::from_secs(15 * 60))
        .build()
        .map_err(|e| AppError::Internal(e.to_string()))?
        .put(url)
        .header(header::CONTENT_LENGTH, body.len())
        .body(body)
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("Upload failed: {e}")))?;
    if !put.status().is_success() {
        return Err(AppError::Internal(format!(
            "Upload failed ({})",
            put.status()
        )));
    }
    set_job(|j| j.stage = "finishing".into()).await;
    device_send(
        reqwest::Method::POST,
        &format!("/devices/self/backups/{id}/complete"),
        None,
    )
    .await
}

/// Runs a backup job unless one is running. Returns false when busy.
async fn run_job<F, Fut>(kind: &str, work: F) -> bool
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<Value, AppError>> + Send,
{
    {
        let mut j = JOB.lock().await;
        if j.running {
            return false;
        }
        *j = Job {
            running: true,
            kind: kind.to_string(),
            stage: "starting".into(),
            started_at: Some(chrono::Utc::now().to_rfc3339()),
            ..Default::default()
        };
    }
    let result = work().await;
    forget_cloud_list().await;
    set_job(|j| {
        j.running = false;
        j.finished_at = Some(chrono::Utc::now().to_rfc3339());
        j.stage = "done".into();
        match &result {
            Ok(v) if v.get("unchanged").and_then(|u| u.as_bool()) == Some(true) => {
                j.ok = Some(true);
                j.message = Some("Nothing changed since the last backup".into());
            }
            Ok(_) => {
                j.ok = Some(true);
                j.message = None;
            }
            Err(e) => {
                j.ok = Some(false);
                j.message = Some(plain(e));
            }
        }
    })
    .await;
    if let Err(e) = &result {
        tracing::warn!("Backup ({kind}) failed: {e}");
    } else {
        tracing::info!("Backup ({kind}) finished");
    }
    true
}

#[derive(Deserialize, Default)]
pub struct BackupsQuery {
    /// Ask Airframes now instead of reusing the list (the page's Retry).
    #[serde(default)]
    refresh: bool,
}

/// The cloud part of GET /backups. The list is reused for a minute and while
/// a backup runs. When Airframes can't be asked, the last list (if any) comes
/// back with `stale` set; otherwise `{ error, code, retry_after }`.
async fn cloud_status(refresh: bool) -> Value {
    let running = JOB.lock().await.running;
    if running {
        if let Some((_, v)) = CLOUD.lock().await.as_ref() {
            return v.clone();
        }
    }
    match cloud_list(refresh).await {
        Ok(v) => v,
        Err(e) => {
            let retry_after = slow_down_left().await;
            let code = if retry_after.is_some() {
                "rate_limited"
            } else if matches!(e, AppError::BadRequest(_)) {
                "refused"
            } else {
                "unreachable"
            };
            let message = plain(&e);
            let last = CLOUD.lock().await.as_ref().map(|(_, v)| v.clone());
            match last {
                Some(mut v) if v.is_object() => {
                    v["stale"] = json!({
                        "message": message,
                        "code": code,
                        "retry_after": retry_after,
                    });
                    v
                }
                _ => json!({ "error": message, "code": code, "retry_after": retry_after }),
            }
        }
    }
}

pub async fn get_backups(
    State(state): State<AppState>,
    Query(query): Query<BackupsQuery>,
) -> Result<Json<Value>, AppError> {
    let refresh = query.refresh;
    // Recovery must remain accessible with a missing or damaged config.
    // Never report a default cloud schedule as active during repair.
    let config = state.config.read_config().await;
    let settings = config.as_ref().map(settings_of).unwrap_or_else(|_| Settings {
        schedule: false,
        ..Settings::default()
    });
    let linked = config.is_ok() && crate::netinstall::device_token().await.is_some();
    let cloud = if linked {
        cloud_status(refresh).await
    } else {
        Value::Null
    };
    let staged = STAGED.lock().await.as_ref().map(|(t, s)| preview(t, s));
    Ok(Json(json!({
        "linked": linked,
        "settings": settings,
        "passphrase_set": passphrase().await.is_some(),
        "job": JOB.lock().await.clone(),
        "cloud": cloud,
        "staged": staged,
        "previous_available": tokio::fs::try_exists(backup::work_dir().join("before-restore-v2.awb")).await.unwrap_or(false)
            && tokio::fs::try_exists(backup::work_dir().join("restore-local-key")).await.unwrap_or(false),
    })))
}

#[derive(Deserialize)]
pub struct SettingsRequest {
    encryption: Option<String>,
    passphrase: Option<String>,
    schedule: Option<bool>,
}

pub async fn put_settings(
    State(state): State<AppState>,
    Json(req): Json<SettingsRequest>,
) -> Result<Json<Value>, AppError> {
    let mut config = state.config.edit_config().await?;
    let mut s = settings_of(&config);
    if let Some(e) = req.encryption {
        if e != "account" && e != "passphrase" {
            return Err(AppError::BadRequest(
                "encryption must be account or passphrase".into(),
            ));
        }
        s.encryption = e;
    }
    if let Some(p) = req.passphrase.filter(|p| !p.is_empty()) {
        if p.chars().count() < MIN_PASSPHRASE {
            return Err(AppError::BadRequest(format!(
                "Use at least {MIN_PASSPHRASE} characters"
            )));
        }
        let path = backup::config_dir().join(PASSPHRASE_FILE);
        tokio::fs::write(&path, p.as_bytes()).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).await;
        }
    }
    if s.encryption == "passphrase" && passphrase().await.is_none() {
        return Err(AppError::BadRequest(
            "Set a passphrase to use passphrase-only backups".into(),
        ));
    }
    if let Some(v) = req.schedule {
        s.schedule = v;
    }
    if !config.preferences.is_object() {
        config.preferences = json!({});
    }
    config.preferences["backups"] = serde_json::to_value(&s)?;
    config.save().await?;
    Ok(Json(json!({ "settings": s })))
}

pub async fn start_cloud(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let s = state.clone();
    let started = {
        let busy = JOB.lock().await.running;
        if busy {
            false
        } else {
            tokio::spawn(async move {
                run_job(
                    "manual",
                    move || async move { cloud_backup(&s, "manual").await },
                )
                .await;
            });
            true
        }
    };
    if !started {
        return Err(AppError::BadRequest("A backup is already running".into()));
    }
    Ok(Json(json!({ "status": "started" })))
}

#[derive(Deserialize)]
pub struct LocalRequest {
    passphrase: String,
    #[serde(default)]
    log_days: Option<u32>,
}

/// A local backup file, passphrase-encrypted, for anyone (no account).
pub async fn download_local(
    State(state): State<AppState>,
    Json(req): Json<LocalRequest>,
) -> Result<impl IntoResponse, AppError> {
    if req.passphrase.chars().count() < MIN_PASSPHRASE {
        return Err(AppError::BadRequest(format!(
            "Use a passphrase of at least {MIN_PASSPHRASE} characters"
        )));
    }
    let contents = gather(&state, "local", req.log_days.unwrap_or(7).min(30)).await?;
    let built = build(contents, Encryption::Passphrase(req.passphrase)).await?;
    let bytes = tokio::fs::read(&built.path).await?;
    let _ = tokio::fs::remove_file(&built.path).await;
    let name = format!(
        "{}-{}.awb",
        if built.manifest.hostname.is_empty() {
            "airwaves"
        } else {
            &built.manifest.hostname
        },
        chrono::Utc::now().format("%Y%m%d-%H%M")
    );
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        bytes,
    ))
}

fn preview(token: &str, s: &backup::Staged) -> Value {
    let count = |p: &str| s.files.iter().filter(|f| f.starts_with(p)).count();
    json!({
        "token": token,
        "manifest": s.manifest,
        "config_files": count("config/"),
        "host_files": backup::host_targets(s).iter().map(|(_, p)| p.clone()).collect::<Vec<_>>(),
        "log_files": count("logs/"),
        "apps": s.manifest.apps,
    })
}

async fn stage(input: PathBuf, dec: Decryption) -> Result<Value, AppError> {
    let token = uuid::Uuid::new_v4().to_string();
    let dir = backup::work_dir().join(format!("restore-{token}"));
    let staged = tokio::task::spawn_blocking(move || {
        let r = backup::read_archive(&input, &dec, &dir);
        let _ = std::fs::remove_file(&input);
        if r.is_err() {
            let _ = std::fs::remove_dir_all(&dir);
        }
        r
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))??;
    let out = preview(&token, &staged);
    let mut slot = STAGED.lock().await;
    if let Some((_, old)) = slot.take() {
        let _ = tokio::fs::remove_dir_all(&old.dir).await;
    }
    *slot = Some((token, staged));
    Ok(out)
}

pub async fn restore_local(headers: HeaderMap, body: Body) -> Result<Json<Value>, AppError> {
    // In a header, not the query string, so it never reaches request logs.
    let pass = headers
        .get("x-backup-passphrase")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let dir = backup::work_dir();
    tokio::fs::create_dir_all(&dir).await?;
    let input = dir.join(format!("upload-{}.awb", uuid::Uuid::new_v4()));
    // Streamed to disk: a backup can be larger than a small board's memory.
    let mut file = tokio::fs::File::create(&input).await?;
    let mut stream = body.into_data_stream();
    let mut size = 0usize;
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                let _ = tokio::fs::remove_file(&input).await;
                return Err(AppError::BadRequest(format!("Upload failed: {e}")));
            }
        };
        size += chunk.len();
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    if size == 0 {
        let _ = tokio::fs::remove_file(&input).await;
        return Err(AppError::BadRequest("Choose a backup file".into()));
    }
    Ok(Json(stage(input, Decryption::Passphrase(pass)).await?))
}

#[derive(Deserialize, Default)]
pub struct CloudRestoreRequest {
    #[serde(default)]
    passphrase: Option<String>,
}

pub async fn restore_cloud(
    Path(id): Path<String>,
    body: Option<Json<CloudRestoreRequest>>,
) -> Result<Json<Value>, AppError> {
    if uuid::Uuid::parse_str(&id).is_err() {
        return Err(AppError::BadRequest("Invalid backup ID".into()));
    }
    let req = body.map(|b| b.0).unwrap_or_default();
    let dl = device_get(&format!("/devices/self/backups/{id}/download")).await?;
    let url = dl
        .get("download_url")
        .and_then(|u| u.as_str())
        .ok_or_else(|| AppError::Internal("Airframes sent no download URL".into()))?;
    let encryption = dl
        .pointer("/backup/encryption")
        .and_then(|e| e.as_str())
        .unwrap_or("account");
    let dec = if encryption == "passphrase" {
        let p = match req.passphrase.filter(|p| !p.is_empty()) {
            Some(p) => p,
            None => passphrase()
                .await
                .ok_or_else(|| AppError::BadRequest("This backup needs its passphrase".into()))?,
        };
        Decryption::Passphrase(p)
    } else {
        let v = device_send(
            reqwest::Method::POST,
            &format!("/devices/self/backups/{id}/identity"),
            None,
        )
        .await?;
        Decryption::Identity(
            v.get("identity")
                .and_then(|i| i.as_str())
                .ok_or_else(|| AppError::Internal("Airframes sent no key".into()))?
                .to_string(),
        )
    };
    let mut resp = reqwest::Client::builder()
        .timeout(Duration::from_secs(15 * 60))
        .build()
        .map_err(|e| AppError::Internal(e.to_string()))?
        .get(url)
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("Download failed: {e}")))?
        .error_for_status()
        .map_err(|e| AppError::Internal(format!("Download failed: {e}")))?;
    let dir = backup::work_dir();
    tokio::fs::create_dir_all(&dir).await?;
    let input = dir.join(format!("download-{id}.awb"));
    // Written as it arrives, not held in memory.
    let mut file = tokio::fs::File::create(&input).await?;
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => file.write_all(&chunk).await?,
            Ok(None) => break,
            Err(e) => {
                drop(file);
                let _ = tokio::fs::remove_file(&input).await;
                return Err(AppError::Internal(format!("Download failed: {e}")));
            }
        }
    }
    file.flush().await?;
    drop(file);
    Ok(Json(stage(input, dec).await?))
}

pub async fn discard_restore() -> Result<Json<Value>, AppError> {
    if let Some((_, s)) = STAGED.lock().await.take() {
        let _ = tokio::fs::remove_dir_all(&s.dir).await;
    }
    Ok(Json(json!({ "discarded": true })))
}

// A device-local key independent of the owner's changeable cloud
// passphrase. The entire backups directory is excluded from archives.
async fn local_key(dir: &std::path::Path) -> Result<String, AppError> {
    let path = dir.join("restore-local-key");
    if !tokio::fs::try_exists(&path).await? {
        let value = uuid::Uuid::new_v4().to_string();
        let tmp = dir.join(format!("local-key-{}.tmp", uuid::Uuid::new_v4()));
        let result = async {
            let mut file = tokio::fs::OpenOptions::new()
                .write(true).create_new(true).mode(0o600).open(&tmp).await?;
            file.write_all(value.as_bytes()).await?;
            file.sync_all().await?;
            tokio::fs::rename(&tmp, &path).await?;
            tokio::fs::File::open(dir).await?.sync_all().await
        }.await;
        if let Err(e) = result {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e.into());
        }
    }
    let key = tokio::fs::read_to_string(path).await?;
    uuid::Uuid::parse_str(&key).map_err(|_| AppError::Internal("Invalid local restore key".into()))?;
    Ok(key)
}

fn publish_snapshot(
    source: &std::path::Path,
    target: &std::path::Path,
    sync: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::fs;
    let dir = fs::File::open(target.parent().expect("snapshot in work directory"))?;
    fs::File::open(source)?.sync_all()?;
    // Preserve the last working inode until the replacement is durable.
    let old = target.with_extension(format!("{}.old", uuid::Uuid::new_v4()));
    let saved = match fs::hard_link(target, &old) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    if let Err(e) = dir.sync_all().and_then(|_| fs::rename(source, target)) {
        if saved { let _ = fs::remove_file(&old); }
        return Err(e);
    }
    if let Err(e) = sync(&dir) {
        if saved { fs::rename(&old, target)?; } else { fs::remove_file(target)?; }
        dir.sync_all()?;
        return Err(e);
    }
    if saved { let _ = fs::remove_file(old); }
    Ok(())
}

async fn save_previous(state: &AppState) -> Result<&'static str, AppError> {
    let dir = backup::work_dir();
    let contents = match gather(state, "pre_restore", 0).await {
        Ok(contents) => contents,
        Err(err) => {
            // An invalid current configuration must be repairable. Preserve
            // its raw bytes separately, keeping any usable undo point.
            match tokio::fs::read(backup::config_dir().join("config.json")).await {
                Ok(bytes) if serde_json::from_slice::<crate::domain::AirwavesConfig>(&bytes).is_err() => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(err),
            }
            Contents {
                manifest: Manifest {
                    format: backup::FORMAT,
                    created_at: chrono::Utc::now().to_rfc3339(),
                    kind: "repair".into(),
                    ..Default::default()
                },
                entries: tokio::task::spawn_blocking(backup::collect_files).await
                    .map_err(|e| AppError::Internal(e.to_string()))?,
            }
        }
    };
    let filename = if contents.manifest.kind == "repair" {
        "before-repair.awb"
    } else {
        if !contents.entries.iter().any(|(name, bytes)| name == "config/config.json"
            && serde_json::from_slice::<crate::domain::AirwavesConfig>(bytes).is_ok()) {
            return Err(AppError::Internal("Safety copy is missing a valid config.json".into()));
        }
        "before-restore-v2.awb"
    };
    let key = local_key(&dir).await?;
    let built = build(contents, Encryption::Passphrase(key)).await?;
    let path = built.path.clone();
    tokio::task::spawn_blocking(move || {
        let result = publish_snapshot(&path, &dir.join(filename), std::fs::File::sync_all);
        if result.is_err() {
            let _ = std::fs::remove_file(&path);
        }
        result
    }).await.map_err(|e| AppError::Internal(e.to_string()))??;
    Ok(filename)
}

/// Staging consumes the input file. Always stage a copy of the undo point.
pub async fn restore_previous() -> Result<Json<Value>, AppError> {
    let _applying = APPLYING.try_lock().map_err(|_| AppError::BadRequest("A restore is running.".into()))?;
    let dir = backup::work_dir();
    let key = tokio::fs::read_to_string(dir.join("restore-local-key")).await?;
    let input = dir.join(format!("previous-{}.awb", uuid::Uuid::new_v4()));
    tokio::fs::copy(dir.join("before-restore-v2.awb"), &input).await?;
    Ok(Json(stage(input, Decryption::Passphrase(key)).await?))
}

static APPLYING: Mutex<()> = Mutex::const_new(());

#[derive(Deserialize)]
pub struct ApplyRequest {
    token: String,
    #[serde(default)]
    confirm_station: bool,
}

/// Applies a staged restore: a safety backup of the current settings (kept
/// on the device), then the settings, host files and apps from the backup.
pub async fn apply_restore(
    State(state): State<AppState>,
    Json(req): Json<ApplyRequest>,
) -> Result<Json<Value>, AppError> {
    if !req.confirm_station {
        return Err(AppError::BadRequest(
            "Confirm station identity and feed restart in the restore preview before applying.".into()
        ));
    }
    let _applying = APPLYING.try_lock().map_err(|_| AppError::BadRequest("A restore is running.".into()))?;
    // Once confirmed, a restore must retain its lock through publication,
    // config writes and app reconciliation even if the HTTP client disconnects.
    tokio::spawn(run_restore(state, req, _applying)).await
        .map_err(|e| AppError::Internal(format!("Restore task failed: {e}")))?
}

async fn run_restore(
    state: AppState,
    req: ApplyRequest,
    _applying: tokio::sync::MutexGuard<'static, ()>,
) -> Result<Json<Value>, AppError> {
    let (staged, safety_backup) = {
        let mut slot = STAGED.lock().await;
        if !matches!(slot.as_ref(), Some((token, _)) if token == &req.token) {
            return Err(AppError::BadRequest("That restore is no longer staged".into()));
        }
        // Leave the preview intact on failure. No settings may be changed
        // until the undo archive is in place.
        let candidate = &slot.as_ref().expect("checked token").1;
        let bytes = tokio::fs::read(candidate.dir.join("config/config.json")).await
            .map_err(|_| AppError::BadRequest("Backup has no config.json".into()))?;
        serde_json::from_slice::<crate::domain::AirwavesConfig>(&bytes)
            .map_err(|_| AppError::BadRequest("Backup contains an invalid config.json".into()))?;
        let safety_backup = save_previous(&state).await.map_err(|e| AppError::Internal(format!(
            "Cannot save the safety copy. No changes applied. {e}"
        )))?;
        (slot.take().expect("staged token checked under lock").1, safety_backup)
    };

    let mut written = 0usize;
    let mut errors: Vec<String> = Vec::new();
    for (from, to) in backup::config_targets(&staged) {
        let r = async {
            if let Some(dir) = to.parent() {
                tokio::fs::create_dir_all(dir).await?;
            }
            tokio::fs::copy(&from, &to).await?;
            Ok::<_, std::io::Error>(())
        }
        .await;
        match r {
            Ok(()) => written += 1,
            Err(e) => errors.push(format!("{}: {e}", to.display())),
        }
    }
    let mut host = 0usize;
    let mut wifi = false;
    for (from, path) in backup::host_targets(&staged) {
        let Ok(bytes) = tokio::fs::read(&from).await else {
            continue;
        };
        let mode = if path.ends_with(".pub") || path == "/etc/timezone" {
            0o644
        } else {
            0o600
        };
        match state.host.restore_host_file(&path, &bytes, mode).await {
            Ok(()) => {
                host += 1;
                wifi |= path.contains("NetworkManager");
            }
            Err(e) => errors.push(format!("{path}: {e}")),
        }
    }
    if wifi {
        let _ = state.host.nmcli_run(&["connection", "reload"]).await;
    }
    let _ = tokio::fs::remove_dir_all(&staged.dir).await;

    // Bring the apps in line with the restored settings.
    let config = state.config.read_config().await?;
    let recorded = crate::handlers::apps::recorded_app_ids(&config);
    let set: std::collections::HashSet<String> = recorded.iter().cloned().collect();
    if let Err(e) = state.docker.prune_unrecorded_app_containers(&set).await {
        errors.push(format!("remove apps: {e}"));
    }
    let mut apps = Vec::new();
    for id in recorded {
        let tag = crate::handlers::apps::recorded_app_image(&config, &id)
            .and_then(|(img, _)| image_tag(&img));
        let env = crate::handlers::apps::recorded_app_env(&config, &id);
        match crate::handlers::apps::reapply_app(&state, &id, env, tag).await {
            Ok(_) => apps.push(id),
            Err(e) => errors.push(format!("{id}: {e}")),
        }
    }
    tracing::info!(
        "Restore applied: {written} settings files, {host} host files, {} apps",
        apps.len()
    );
    Ok(Json(json!({
        "restored": true,
        "config_files": written,
        "host_files": host,
        "apps": apps,
        "errors": errors,
        "safety_backup": safety_backup,
    })))
}

/// The tag of an image reference (`ghcr.io/x/y:1.2` gives `1.2`); None for
/// digests and untagged names, which take the catalog's image.
pub(crate) fn image_tag(image: &str) -> Option<String> {
    if image.contains('@') {
        return None;
    }
    let (_, tag) = image.rsplit_once(':')?;
    (!tag.contains('/') && !tag.is_empty()).then(|| tag.to_string())
}

pub async fn delete_cloud(Path(id): Path<String>) -> Result<Json<Value>, AppError> {
    if uuid::Uuid::parse_str(&id).is_err() {
        return Err(AppError::BadRequest("Invalid backup ID".into()));
    }
    device_send(
        reqwest::Method::DELETE,
        &format!("/devices/self/backups/{id}"),
        None,
    )
    .await?;
    forget_cloud_list().await;
    Ok(Json(json!({ "deleted": true })))
}

/// Called before an OS or app update: a cloud backup when the device is
/// linked and the plan allows it. Never blocks the update for long.
pub async fn before_update(state: &AppState) {
    if crate::netinstall::device_token().await.is_none() {
        return;
    }
    let s = state.clone();
    let fut = run_job("pre_update", move || async move {
        cloud_backup(&s, "pre_update").await
    });
    if tokio::time::timeout(Duration::from_secs(300), fut)
        .await
        .is_err()
    {
        tracing::warn!("Backup before update took over 5 minutes; updating anyway");
    }
}

/// Daily cloud backups at a quiet hour, only for linked devices whose plan
/// includes backups and whose owner left the schedule on.
pub fn spawn_scheduler(state: AppState) {
    tokio::spawn(async move {
        // A random minute in the night spreads devices out.
        let minute: u32 = rand::random::<u32>() % 240;
        let mut last_day = String::new();
        loop {
            tokio::time::sleep(Duration::from_secs(600)).await;
            if crate::netinstall::device_token().await.is_none() {
                continue;
            }
            let now = chrono::Local::now();
            let mins = chrono::Timelike::hour(&now) * 60 + chrono::Timelike::minute(&now);
            let day = now.format("%Y-%m-%d").to_string();
            if day == last_day || !(60 + minute..60 + minute + 30).contains(&mins) {
                continue;
            }
            let Ok(config) = state.config.read_config().await else {
                continue;
            };
            if !settings_of(&config).schedule {
                continue;
            }
            last_day = day;
            let s = state.clone();
            run_job("scheduled", move || async move {
                cloud_backup(&s, "scheduled").await
            })
            .await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_directory_sync_preserves_undo_point() {
        use std::fs;
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let source = dir.join("candidate");
        let target = dir.join("undo");
        for old in [None, Some("last good")] {
            if let Some(value) = old { fs::write(&target, value).unwrap(); }
            fs::write(&source, "next").unwrap();
            assert!(publish_snapshot(&source, &target, |_| Err(std::io::Error::other("sync failed"))).is_err());
            assert_eq!(fs::read_to_string(&target).ok().as_deref(), old);
        }
        fs::write(&source, "next").unwrap();
        publish_snapshot(&source, &target, fs::File::sync_all).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "next");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn safety_copy_key_is_private_and_stable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        tokio::fs::create_dir(&dir).await.unwrap();
        let first = local_key(&dir).await.unwrap();
        assert_eq!(local_key(&dir).await.unwrap(), first);
        let path = dir.join("restore-local-key");
        assert_eq!(tokio::fs::metadata(&path).await.unwrap().permissions().mode() & 0o777, 0o600);
        tokio::fs::write(&path, "").await.unwrap();
        assert!(local_key(&dir).await.is_err());
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[test]
    fn legacy_apply_does_not_confirm_station_transfer() {
        let req: ApplyRequest = serde_json::from_value(json!({"token":"t"})).unwrap();
        assert!(!req.confirm_station);
    }

    #[test]
    fn retry_after_comes_from_the_header_within_bounds() {
        let mut h = reqwest::header::HeaderMap::new();
        assert_eq!(retry_after_secs(&h), DEFAULT_RETRY_AFTER);
        h.insert(reqwest::header::RETRY_AFTER, "17".parse().unwrap());
        assert_eq!(retry_after_secs(&h), 17);
        h.insert(reqwest::header::RETRY_AFTER, "0".parse().unwrap());
        assert_eq!(retry_after_secs(&h), 1);
        h.insert(reqwest::header::RETRY_AFTER, "99999".parse().unwrap());
        assert_eq!(retry_after_secs(&h), 3600);
    }

    #[tokio::test]
    async fn a_throttled_list_keeps_the_last_one_and_says_when_it_retries() {
        *CLOUD.lock().await = Some((None, json!({ "backups": [], "available": true })));
        *SLOW_DOWN.lock().await = Some(Instant::now() + Duration::from_secs(30));
        let v = cloud_status(true).await;
        assert_eq!(v["available"], json!(true));
        assert_eq!(v["stale"]["code"], json!("rate_limited"));
        let secs = v["stale"]["retry_after"].as_u64().unwrap();
        assert!((1..=30).contains(&secs));
        assert!(!v["stale"]["message"]
            .as_str()
            .unwrap()
            .contains("Throttler"));

        *CLOUD.lock().await = None;
        let v = cloud_status(false).await;
        assert_eq!(v["code"], json!("rate_limited"));
        assert!(v["error"]
            .as_str()
            .unwrap()
            .starts_with("Airframes is busy"));
        *SLOW_DOWN.lock().await = None;
    }

    #[test]
    fn image_tags() {
        assert_eq!(
            image_tag("ghcr.io/airframesio/xng:0.30.0").as_deref(),
            Some("0.30.0")
        );
        assert_eq!(image_tag("localhost:5000/xng"), None);
        assert_eq!(image_tag("ghcr.io/x/y@sha256:abc"), None);
        assert_eq!(image_tag("xng"), None);
    }

    #[test]
    fn settings_default_to_account_encryption_and_a_schedule() {
        let s: Settings = serde_json::from_value(json!({})).unwrap();
        assert_eq!(s.encryption, "account");
        assert!(s.schedule);
        let s: Settings =
            serde_json::from_value(json!({ "encryption": "passphrase", "schedule": false }))
                .unwrap();
        assert_eq!(s.encryption, "passphrase");
        assert!(!s.schedule);
    }
}
