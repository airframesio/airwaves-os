use axum::extract::{Path, State};
use axum::Json;
use serde::Deserialize;

use crate::domain::{CatalogApp, ContainerInfo};
use crate::ports::{ConfigPort, DockerPort, HardwarePort};
use crate::{AppError, AppState};

pub(crate) const ACARSDEC_FORWARD_TO_HUB_KEY: &str = "AIRWAVES_FORWARD_TO_ACARSHUB";

/// Load the full app catalog: prefer /etc/airwaves/catalog.json, fall back to
/// the built-in default set.
pub async fn load_catalog() -> Vec<CatalogApp> {
    let catalog_path = std::path::Path::new("/etc/airwaves/catalog.json");
    if let Ok(content) = tokio::fs::read_to_string(catalog_path).await {
        if let Ok(catalog) = serde_json::from_str::<Vec<CatalogApp>>(&content) {
            return supported_catalog(catalog);
        }
        tracing::warn!("catalog.json present but failed to parse; using default catalog");
    }
    supported_catalog(default_catalog())
}

// Apply to cached catalogs too. An existing container can still be stopped
// or removed, but an unverified image cannot replace it on an auto-update.
fn supported_catalog(mut apps: Vec<CatalogApp>) -> Vec<CatalogApp> {
    apps.retain(|app| app.id != "satdump");
    for app in &mut apps {
        app.suggested_feeds.retain(|f| {
            !f.id.starts_with("marinetraffic-")
                && !f.host.eq_ignore_ascii_case("feed.airframes.io")
        });
    }
    apps
}

fn require_supported_app(id: &str) -> Result<(), AppError> {
    if id == "satdump" {
        return Err(AppError::BadRequest(
            "SatDump installation and updates are paused until the image and capture command are verified for this device.".into()
        ));
    }
    Ok(())
}

/// Returns the app catalog.
pub async fn list_catalog() -> Result<Json<Vec<CatalogApp>>, AppError> {
    Ok(Json(load_catalog().await))
}

#[derive(Deserialize)]
pub struct InstallRequest {
    #[serde(default)]
    pub receiver_revision: Option<String>,
    pub app_id: String,
    /// Environment overrides from the install wizard, merged on top of the
    /// catalog app's defaults. The frontend composes SDR assignment here too
    /// (e.g. SOAPYSDR=driver=rtlsdr,serial=00000001), keeping the backend
    /// generic.
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    /// Radios (device ids) to take from apps that aren't using them, or
    /// from xng (see `xng_radios`).
    #[serde(default)]
    pub reclaim: Vec<String>,
    /// Optional image tag/version to install (e.g. "latest" or "v3.2"). When
    /// set, the catalog image's tag is replaced with this so a user can pin a
    /// specific app version. Empty/absent = use the catalog image as-is.
    #[serde(default)]
    pub image_tag: Option<String>,
}

#[derive(Deserialize)]
pub struct UpdateAppConfigRequest {
    #[serde(default)]
    pub receiver_revision: Option<String>,
    /// Environment overrides to persist and apply to the installed app.
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    /// Radios (device ids) to take from apps that aren't using them, or
    /// from xng (see `xng_radios`).
    #[serde(default)]
    pub reclaim: Vec<String>,
    /// Optional image tag/version to use while recreating the app container.
    #[serde(default)]
    pub image_tag: Option<String>,
}

/// Replace the tag portion of an image reference, preserving any registry host
/// (which may itself contain a ':port'). "ghcr.io/x/y:latest" + "v2" ->
/// "ghcr.io/x/y:v2". A digest pin (containing '@') or empty tag is left as-is.
fn retag_image(image: &str, tag: &str) -> String {
    let tag = tag.trim();
    if tag.is_empty() || image.contains('@') {
        return image.to_string();
    }
    match image.rsplit_once('/') {
        Some((prefix, last)) => {
            let last = last.split(':').next().unwrap_or(last);
            format!("{prefix}/{last}:{tag}")
        }
        None => {
            let base = image.split(':').next().unwrap_or(image);
            format!("{base}:{tag}")
        }
    }
}

fn resolve_install_keys(
    overrides: &mut std::collections::HashMap<String, String>,
    saved: &std::collections::HashMap<String, String>,
) -> Result<(), AppError> {
    // A masked value can only reuse that exact stored setting. Never
    // interpolate a sibling credential into caller-supplied text.
    for (key, value) in overrides {
        if value.contains(super::config::REDACTED) {
            *value = saved.get(key)
                .filter(|s| !s.is_empty() && !s.contains(super::config::REDACTED))
                .ok_or_else(|| AppError::BadRequest(format!("Re-enter {key} for this app.")))?.clone();
        }
    }
    Ok(())
}

fn apply_app_overrides(
    app: &mut CatalogApp,
    env: std::collections::HashMap<String, String>,
    image_tag: Option<String>,
) {
    for (k, v) in env {
        // Reapply already seeded this app with its recorded settings.
        // This includes combined settings with a credential masked inside.
        if v.contains(super::config::REDACTED) {
            continue;
        }
        app.env.insert(k, v);
    }
    if let Some(tag) = image_tag.as_deref() {
        let tag = tag.trim();
        if !tag.is_empty() {
            app.image = retag_image(&app.image, tag);
            app.version = tag.to_string();
        }
    }
}

fn is_local_acarshub_target(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    matches!(
        value.as_str(),
        "airwaves-acarshub" | "acarshub" | "localhost" | "127.0.0.1"
    )
}

fn clear_acarsdec_local_hub_output(env: &mut std::collections::HashMap<String, String>) {
    // These empty values intentionally override docker-acarsdec image defaults.
    // If omitted entirely, the image may fall back to its own bridge target.
    env.insert("OUTPUT_SERVER".to_string(), String::new());
    env.insert("OUTPUT_SERVER_PORT".to_string(), String::new());
    env.insert("OUTPUT_SERVER_MODE".to_string(), String::new());
    env.insert(ACARSDEC_FORWARD_TO_HUB_KEY.to_string(), "false".to_string());
}

pub(crate) fn configure_acarsdec_output_policy(
    app: &mut CatalogApp,
    acarshub_installed: bool,
) -> Result<(), AppError> {
    if app.id != "acarsdec" || crate::routes::acars::paused(&app.env) {
        return Ok(());
    }

    if env_enabled(&app.env, ACARSDEC_FORWARD_TO_HUB_KEY) {
        if !acarshub_installed {
            return Err(AppError::BadRequest(
                "Install ACARS Hub before enabling local ACARS Hub output for acarsdec."
                    .to_string(),
            ));
        }
        app.env
            .insert("OUTPUT_SERVER".to_string(), "airwaves-acarshub".to_string());
        app.env
            .insert("OUTPUT_SERVER_PORT".to_string(), "5550".to_string());
        app.env
            .insert("OUTPUT_SERVER_MODE".to_string(), "udp".to_string());
        return Ok(());
    }

    let output_server = app
        .env
        .get("OUTPUT_SERVER")
        .map(|v| v.trim())
        .unwrap_or_default();
    if output_server.is_empty() || is_local_acarshub_target(output_server) {
        clear_acarsdec_local_hub_output(&mut app.env);
    }

    Ok(())
}

fn repair_recorded_acarsdec_output_env(
    env: &mut std::collections::HashMap<String, String>,
    acarshub_installed: bool,
) -> bool {
    let before = env.clone();
    // Releases before 1.0.59 recorded "--output json:...", which
    // docker-acarsdec passes as one argument and acarsdec rejects.
    if let Some(extra) = env.get_mut("ACARSDEC_COMMAND_EXTRA") {
        if let Some(rest) = extra.trim().strip_prefix("--output ") {
            *extra = format!("--output={}", rest.trim());
        }
    }
    // Preserve the paused destination even when the hub is temporarily absent.
    // Resume checks the current hub installation and output policy again.
    if crate::routes::acars::paused(env) {
        return *env != before;
    }
    let wants_hub = env_enabled(env, ACARSDEC_FORWARD_TO_HUB_KEY);
    if wants_hub && acarshub_installed {
        env.insert("OUTPUT_SERVER".to_string(), "airwaves-acarshub".to_string());
        env.insert("OUTPUT_SERVER_PORT".to_string(), "5550".to_string());
        env.insert("OUTPUT_SERVER_MODE".to_string(), "udp".to_string());
    } else {
        let output_server = env
            .get("OUTPUT_SERVER")
            .map(|v| v.trim())
            .unwrap_or_default();
        if wants_hub || output_server.is_empty() || is_local_acarshub_target(output_server) {
            clear_acarsdec_local_hub_output(env);
        }
    }
    *env != before
}

/// The app as its container gets it: blank position keys filled from the
/// station location (the recorded env keeps them blank).
fn with_position(app: &CatalogApp, config: &crate::domain::AirwavesConfig) -> CatalogApp {
    let mut run = app.clone();
    crate::location::fill_position(&mut run, config);
    run
}

pub async fn install_app(
    State(state): State<AppState>,
    Json(req): Json<InstallRequest>,
) -> Result<Json<crate::domain::ContainerInfo>, AppError> {
    crate::routes::receiver::finish(req.receiver_revision.is_some(), install(state, req)).await
}

async fn install(state: AppState, req: InstallRequest) -> Result<Json<ContainerInfo>, AppError> {
    require_supported_app(&req.app_id)?;
    let route_edit = crate::routes::EDIT.lock().await;
    let catalog = load_catalog().await;
    let app = catalog
        .iter()
        .find(|a| a.id == req.app_id)
        .ok_or_else(|| AppError::NotFound(format!("App '{}' not found in catalog", req.app_id)))?;

    // Apply the wizard's choices on top of the catalog defaults: env overrides
    // (SDR assignment, frequencies, …) and an optional pinned image tag. Without
    // the env merge, the user's selections would be silently dropped at install.
    let mut app = app.clone();
    crate::xng::local_defaults(&mut app);
    let pinned = is_pinned_tag(&app, req.image_tag.as_deref());
    // Reinstall can submit the same placeholders as a settings edit.
    // Resolve only requested secrets and only for the same recorded app.
    let mut overrides = req.env;
    let mut config = state.config.read_config().await?;
    let saved = recorded_app_env(&config, &app.id);
    super::config::aussie::restore(&app.id, &mut overrides, &saved)?;
    resolve_install_keys(&mut overrides, &saved)?;
    apply_app_overrides(&mut app, overrides, req.image_tag);
    if app.id == crate::xng::APP_ID {
        crate::xng::clear_session_records(&mut app.env);
    }

    if let Some(expected) = req.receiver_revision.as_deref() {
        let client = crate::routes::receiver::find(&state, &app.id).await?;
        crate::routes::receiver::check(&config, &app.id, client.as_ref(), expected, true)?;
    }
    let before = config.clone();
    let released = crate::xng_radios::plan_reclaim(&state, &app.id, &req.reclaim, &mut config).await?;
    let recorded_ids = recorded_app_ids(&config);
    let acarshub_installed = recorded_ids.iter().any(|id| id == "acarshub");
    configure_acarsdec_output_policy(&mut app, acarshub_installed)?;

    let mut bundled_apps = if app.id == "acarshub" {
        prepare_acarshub_bundle(&catalog, &mut app, Some(&config))
    } else {
        Vec::new()
    };

    let devices = state.hardware.list_sdr_devices()?;
    crate::sdr::enrich_app_sdr_metadata(&mut app, &devices);
    for bundled_app in &mut bundled_apps {
        crate::sdr::enrich_app_sdr_metadata(bundled_app, &devices);
    }

    validate_sdr_assignments(
        &state,
        &[app.clone()],
        &bundled_apps,
        Some(&config),
        Some(&devices),
    )
    .await?;

    // Before the MLAT check: it settles whether this feeder sends MLAT.
    crate::adsb_networks::prepare(&mut app)?;
    crate::ais_networks::prepare(&mut app)?;
    crate::location::check_mlat_install(&app, &config)?;
    check_field_formats(&app)?;
    let source_facts = crate::app_sources::facts(&state, &config).await;
    let reapply_sources = crate::app_sources::check(&mut app, &catalog, &source_facts)?;
    if !released.is_empty() {
        crate::routes::validate(Some(&before), &config)?;
    }
    crate::routes::check_apps(&config, &app, &bundled_apps)?;
    // Nothing may fail on the settings once another app has been stopped.
    crate::xng_radios::check_sources_stay(&app.env, &released).map_err(AppError::BadRequest)?;
    if app.id == crate::autorx::APP_ID {
        crate::autorx::check(&app, &config)?;
    }
    crate::xng_radios::commit_reclaim(&state, &before, &config, &released).await?;
    if app.id == crate::xng::APP_ID {
        crate::xng::prepare(&mut app, &config, &devices).await?;
    }
    let station_cfg = if app.id == crate::autorx::APP_ID {
        Some(crate::autorx::prepare(&app, &config).await?)
    } else {
        None
    };
    // The AIS relay reads its networks and keys from a file of its own.
    let relay_cfg = crate::ais_networks::write_config_for(&app).await?;

    if req.receiver_revision.is_some() {
        let container = install_receiver(&state, &config, &app, pinned, None).await?;
        drop(route_edit);
        reapply_source_apps(&state, &app.id, reapply_sources).await;
        return Ok(Json(container));
    }
    let installed = state.docker.install_app(&with_position(&app, &config)).await;
    if app.id == crate::xng::APP_ID {
        crate::xng::finish_station(installed.is_ok()).await;
    }
    // On an error the dropped station.cfg puts the previous one back.
    let container = installed?;
    if let Some(cfg) = station_cfg {
        cfg.commit();
    }
    if let Some(cfg) = relay_cfg {
        cfg.commit();
    }
    // Record the install in config.json so the app set survives reboots and the
    // manager can reconcile (re-create) it if its container ever goes missing.
    if let Err(e) = record_installed_app(&state, &app, pinned).await {
        tracing::warn!("Installed {} but failed to record in config: {}", app.id, e);
    }

    for bundled_app in bundled_apps {
        let bundled_id = bundled_app.id.clone();
        match state.docker.install_app(&with_position(&bundled_app, &config)).await {
            Ok(_) => {
                if let Err(e) = record_installed_app(&state, &bundled_app, false).await {
                    tracing::warn!(
                        "Installed bundled {} but failed to record in config: {}",
                        bundled_id,
                        e
                    );
                }
            }
            Err(e) => {
                return Err(AppError::Internal(format!(
                    "Installed ACARS Hub, but failed to install bundled source app {bundled_id}: {e}"
                )));
            }
        }
    }

    drop(route_edit);
    reapply_source_apps(&state, &app.id, reapply_sources).await;
    Ok(Json(container))
}

pub async fn update_app_config(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateAppConfigRequest>,
) -> Result<Json<crate::domain::ContainerInfo>, AppError> {
    let requested_id = id
        .strip_prefix("airwaves-")
        .map(str::to_string)
        .unwrap_or(id);
    crate::routes::receiver::finish(req.receiver_revision.is_some(), async move {
        reapply_with_reclaim(
            &state, &requested_id, req.env, req.image_tag, &req.reclaim,
            req.receiver_revision.as_deref(),
        ).await.map(Json)
    }).await
}

/// Recreate an installed app from the current catalog entry plus its recorded
/// env, with optional env overrides and image tag. This is the one path that
/// recreates app containers (config edits and auto-update both use it), so
/// per-app preparation hooks belong here.
pub async fn reapply_app(
    state: &AppState,
    requested_id: &str,
    env: std::collections::HashMap<String, String>,
    image_tag: Option<String>,
) -> Result<crate::domain::ContainerInfo, AppError> {
    reapply_with_reclaim(state, requested_id, env, image_tag, &[], None).await
}

/// Whether a reapply's settings differ from the recorded ones. Both are
/// compared in the form restore leaves them: a masked key filled back in, its
/// port, or an older manager's packed key moved to its own setting is not a
/// change.
pub(crate) fn settings_changed(
    app_id: &str,
    env: &std::collections::HashMap<String, String>,
    recorded: &std::collections::HashMap<String, String>,
) -> bool {
    let mut normalized = recorded.clone();
    let recorded = match super::config::aussie::restore(app_id, &mut normalized, recorded) {
        Ok(()) => &normalized,
        Err(_) => recorded,
    };
    env.iter().any(|(key, value)| recorded.get(key) != Some(value))
}

async fn reapply_with_reclaim(
    state: &AppState,
    requested_id: &str,
    env: std::collections::HashMap<String, String>,
    image_tag: Option<String>,
    reclaim: &[String],
    receiver_revision: Option<&str>,
) -> Result<crate::domain::ContainerInfo, AppError> {
    require_supported_app(requested_id)?;
    let route_edit = crate::routes::EDIT.lock().await;
    let catalog = load_catalog().await;
    let app = catalog
        .iter()
        .find(|a| a.id == requested_id)
        .ok_or_else(|| AppError::NotFound(format!("App '{requested_id}' not found in catalog")))?;

    let mut config = state.config.read_config().await?;
    // Preserve a dedicated client's pause across location and image updates.
    let client = if crate::adsb_networks::is_feeder_app(requested_id) {
        crate::routes::receiver::find(state, requested_id).await?
    } else {
        None
    };
    if let Some(expected) = receiver_revision {
        crate::routes::receiver::check(&config, requested_id, client.as_ref(), expected, false)?;
    }
    let stopped = match client.as_ref().map(|c| c.state.as_str()) {
        Some("created" | "exited") => client.as_ref().map(|c| c.id.as_str()),
        Some("running") | None => None,
        _ => return Err(AppError::BadRequest("Wait for the feeder to settle before updating it.".into())),
    };
    if requested_id == crate::xng::APP_ID {
        // xng's radio records are rewritten on every apply, so a converter
        // offset typed onto one (`offset=120M`) becomes the radio's setting.
        let typed = crate::radio_settings::offsets_from_records(
            &env,
            &recorded_app_env(&config, requested_id),
        );
        if !typed.is_empty() {
            config = crate::handlers::hardware::save_radio_offsets(state, &typed).await?;
        }
    }
    let before = config.clone();
    let released = crate::xng_radios::plan_reclaim(state, requested_id, reclaim, &mut config).await?;
    let mut app = app.clone();
    crate::xng::local_defaults(&mut app);
    for (k, v) in recorded_app_env(&config, requested_id) {
        app.env.insert(k, v);
    }
    let pinned = is_pinned_tag(&app, image_tag.as_deref());
    // Restore sends the entire recorded map. Treat identical settings
    // like an automatic reapply, not a new source selection.
    let mut env = env;
    super::config::aussie::restore(requested_id, &mut env, &app.env)?;
    let changed = settings_changed(requested_id, &env, &app.env);
    apply_app_overrides(&mut app, env, image_tag);
    if app.id == crate::xng::APP_ID {
        crate::xng::clear_session_records(&mut app.env);
    }
    let recorded_ids = recorded_app_ids(&config);
    let acarshub_installed = recorded_ids.iter().any(|id| id == "acarshub");
    configure_acarsdec_output_policy(&mut app, acarshub_installed)?;

    let mut bundled_apps = if app.id == "acarshub" {
        prepare_acarshub_bundle(&catalog, &mut app, Some(&config))
    } else {
        Vec::new()
    };

    let devices = state.hardware.list_sdr_devices()?;
    crate::sdr::enrich_app_sdr_metadata(&mut app, &devices);
    for bundled_app in &mut bundled_apps {
        crate::sdr::enrich_app_sdr_metadata(bundled_app, &devices);
    }

    validate_sdr_assignments(
        state,
        &[app.clone()],
        &bundled_apps,
        Some(&config),
        Some(&devices),
    )
    .await?;

    // A previously configured feeder can keep forwarding native frames.
    // Disable only the unverified clock before building the MLAT endpoints.
    if !changed {
        crate::location::migrate_xng_mlat(&mut app);
    }
    // Before the MLAT check: it settles whether this feeder sends MLAT.
    crate::adsb_networks::prepare(&mut app)?;
    crate::ais_networks::prepare(&mut app)?;
    crate::location::check_mlat_install(&app, &config)?;
    check_field_formats(&app)?;
    let source_facts = crate::app_sources::facts(state, &config).await;
    // A config change must name a source that works. Updates and location
    // changes (no new settings) go ahead with the recorded source, so a
    // source that went away never blocks them.
    let reapply_sources = match crate::app_sources::check(&mut app, &catalog, &source_facts) {
        Ok(r) => r,
        Err(e) if !changed => {
            tracing::warn!("{}: {}", app.id, e);
            Vec::new()
        }
        Err(e) => return Err(e),
    };
    if !released.is_empty() {
        crate::routes::validate(Some(&before), &config)?;
    }
    // A new image can add routes too (xng 0.37 starts sending to the
    // datalink networks), so an image change is checked like a new setting.
    let image_changed = recorded_app_image(&config, &app.id).is_some_and(|(image, _)| image != app.image);
    if changed || image_changed || !released.is_empty() {
        crate::routes::check_apps(&config, &app, &bundled_apps)?;
    }
    // Nothing may fail on the settings once another app has been stopped.
    crate::xng_radios::check_sources_stay(&app.env, &released).map_err(AppError::BadRequest)?;
    if app.id == crate::autorx::APP_ID {
        crate::autorx::check(&app, &config)?;
    }
    crate::xng_radios::commit_reclaim(state, &before, &config, &released).await?;
    if app.id == crate::xng::APP_ID {
        crate::xng::prepare(&mut app, &config, &devices).await?;
    }
    let station_cfg = if app.id == crate::autorx::APP_ID {
        Some(crate::autorx::prepare(&app, &config).await?)
    } else {
        None
    };
    // The AIS relay reads its networks and keys from a file of its own.
    let relay_cfg = crate::ais_networks::write_config_for(&app).await?;

    if receiver_revision.is_some() {
        let container = install_receiver(state, &config, &app, pinned, client.as_ref()).await?;
        drop(route_edit);
        reapply_source_apps(state, &app.id, reapply_sources).await;
        return Ok(container);
    }
    let installed = state.docker.replace_app(&with_position(&app, &config), stopped).await;
    if app.id == crate::xng::APP_ID {
        crate::xng::finish_station(installed.is_ok()).await;
    }
    // On an error the dropped station.cfg puts the previous one back.
    let container = installed?;
    if let Some(cfg) = station_cfg {
        cfg.commit();
    }
    if let Some(cfg) = relay_cfg {
        cfg.commit();
    }
    if let Err(e) = record_installed_app(state, &app, pinned).await {
        tracing::warn!("Updated {} but failed to record new config: {}", app.id, e);
    }

    for bundled_app in bundled_apps {
        let bundled_id = bundled_app.id.clone();
        match state.docker.install_app(&with_position(&bundled_app, &config)).await {
            Ok(_) => {
                if let Err(e) = record_installed_app(state, &bundled_app, false).await {
                    tracing::warn!(
                        "Updated bundled {} but failed to record new config: {}",
                        bundled_id,
                        e
                    );
                }
            }
            Err(e) => {
                return Err(AppError::Internal(format!(
                    "Updated ACARS Hub, but failed to update bundled source app {bundled_id}: {e}"
                )));
            }
        }
    }

    drop(route_edit);
    reapply_source_apps(state, &app.id, reapply_sources).await;
    Ok(container)
}

/// Re-create the source apps an install needs restarted (xng, to open its
/// Beast output). Failures are logged: the app itself is installed, and its
/// status shows the source as unreachable.
/// The image tag a re-apply must keep: the user's pinned version, or None
/// when the app follows the catalog.
pub async fn pinned_image_tag(state: &AppState, id: &str) -> Option<String> {
    let config = state.config.read_config().await.ok()?;
    recorded_app_image(&config, id)
        .filter(|(_, pinned)| *pinned)
        .and_then(|(img, _)| crate::handlers::backups::image_tag(&img))
}

async fn reapply_source_apps(state: &AppState, for_app: &str, ids: Vec<String>) {
    for id in ids {
        tracing::info!("{for_app}: re-applying {id} so it serves the data {for_app} needs");
        let tag = pinned_image_tag(state, &id).await;
        if let Err(e) = Box::pin(reapply_app(state, &id, Default::default(), tag)).await {
            tracing::warn!("{for_app}: re-applying {id} failed: {e}");
        }
    }
}

/// Values the catalog gives a format for (`uuid`) must have it.
fn check_field_formats(app: &CatalogApp) -> Result<(), AppError> {
    for f in &app.config_fields {
        if f.format.as_deref() != Some("uuid") {
            continue;
        }
        let v = app.env.get(&f.key).map(|v| v.trim()).unwrap_or("");
        if v.is_empty() && !f.required {
            continue;
        }
        if app.id == crate::planewatch::APP_ID && f.key == crate::planewatch::API_KEY {
            crate::planewatch::check_api_key(v).map_err(AppError::BadRequest)?;
        } else if uuid::Uuid::parse_str(v).map_or(true, |u| u.is_nil()) {
            return Err(AppError::BadRequest(format!("{}: expected an ID like 0a1b2c3d-1234-5678-9abc-0123456789ab.", f.label)));
        }
    }
    Ok(())
}

/// True when an explicit image tag selects a version other than the catalog's.
/// Pinned apps keep their tag when auto-update runs.
fn is_pinned_tag(app: &CatalogApp, image_tag: Option<&str>) -> bool {
    image_tag
        .map(str::trim)
        .is_some_and(|t| !t.is_empty() && t != app.version && retag_image(&app.image, t) != app.image)
}

fn env_enabled(env: &std::collections::HashMap<String, String>, key: &str) -> bool {
    env.get(key)
        .map(|v| {
            let v = v.trim();
            v.eq_ignore_ascii_case("true") || v == "1" || v.eq_ignore_ascii_case("yes")
        })
        .unwrap_or(false)
}

fn env_value(env: &std::collections::HashMap<String, String>, key: &str, default: &str) -> String {
    env.get(key)
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .unwrap_or(default)
        .to_string()
}

async fn validate_sdr_assignments(
    state: &AppState,
    primary_apps: &[CatalogApp],
    bundled_apps: &[CatalogApp],
    config: Option<&crate::domain::AirwavesConfig>,
    devices: Option<&[crate::domain::SdrDevice]>,
) -> Result<(), AppError> {
    let owned_config;
    let config = match config {
        Some(config) => config,
        None => {
            owned_config = state.config.read_config().await?;
            &owned_config
        }
    };
    let owned_devices;
    let devices = match devices {
        Some(devices) => devices,
        None => {
            owned_devices = state.hardware.list_sdr_devices()?;
            &owned_devices
        }
    };
    let mut targets = primary_apps.to_vec();
    targets.extend(bundled_apps.iter().cloned());
    crate::sdr::validate_app_sdr_assignments(config, &targets, devices)
        .map_err(AppError::BadRequest)
}

fn copy_sdr_metadata(
    source_env: &std::collections::HashMap<String, String>,
    source_key: &str,
    target_env: &mut std::collections::HashMap<String, String>,
    target_key: &str,
) {
    let source_meta_key = crate::sdr::sdr_id_env_key(source_key);
    let Some(device_id) = source_env
        .get(&source_meta_key)
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    else {
        return;
    };

    target_env.insert(
        crate::sdr::sdr_id_env_key(target_key),
        device_id.to_string(),
    );
}

/// Where ACARS Hub reads the companion dumpvdl2 (its built-in ZMQ server).
const LOCAL_DUMPVDL2_ZMQ: &str = "zmq://airwaves-dumpvdl2:5555";

/// A comma-separated connection list with `extra` added once.
fn with_connection(list: &str, extra: &str) -> String {
    let mut items: Vec<&str> = list
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !items.iter().any(|s| s.eq_ignore_ascii_case(extra)) {
        items.push(extra);
    }
    items.join(",")
}

fn preserve_decoder_output(
    source: &mut CatalogApp,
    previous: &std::collections::HashMap<String, String>,
    existing: bool,
) {
    // Rebuilding an existing companion is not consent to restore a removed
    // destination, change a custom one or resume a paused one.
    if crate::routes::acars::paused(previous) || (existing && previous.contains_key("OUTPUT_SERVER")) {
        for key in [
            ACARSDEC_FORWARD_TO_HUB_KEY, "OUTPUT_SERVER", "OUTPUT_SERVER_PORT",
            "OUTPUT_SERVER_MODE", crate::routes::acars::PAUSED, "ACARSDEC_COMMAND_EXTRA",
        ] {
            if let Some(value) = previous.get(key) {
                source.env.insert(key.into(), value.clone());
            } else if key == ACARSDEC_FORWARD_TO_HUB_KEY {
                source.env.insert(key.into(), "false".into());
            }
        }
    }
}

fn prepare_acarshub_bundle(
    catalog: &[CatalogApp],
    hub: &mut CatalogApp,
    config: Option<&crate::domain::AirwavesConfig>,
) -> Vec<CatalogApp> {
    let mut bundled = Vec::new();

    if env_enabled(&hub.env, "ENABLE_LOCAL_ACARSDEC") {
        hub.env
            .insert("ENABLE_ACARS".to_string(), "true".to_string());
        hub.env.insert(
            "ACARS_CONNECTIONS".to_string(),
            env_value(&hub.env, "ACARS_CONNECTIONS", "udp://0.0.0.0:5550"),
        );

        if let Some(source) = catalog.iter().find(|a| a.id == "acarsdec").cloned() {
            let mut source = source;
            source.env.insert(
                "SOAPYSDR".to_string(),
                env_value(&hub.env, "LOCAL_ACARSDEC_SDR", "driver=rtlsdr"),
            );
            copy_sdr_metadata(&hub.env, "LOCAL_ACARSDEC_SDR", &mut source.env, "SOAPYSDR");
            source.env.insert(
                "FREQUENCIES".to_string(),
                env_value(
                    &hub.env,
                    "LOCAL_ACARSDEC_FREQUENCIES",
                    "130.025;130.450;131.125;131.550",
                ),
            );
            source.env.insert(
                "FEED_ID".to_string(),
                env_value(&hub.env, "LOCAL_ACARSDEC_FEED_ID", "airwaves-acarsdec"),
            );
            source
                .env
                .insert(ACARSDEC_FORWARD_TO_HUB_KEY.to_string(), "true".to_string());
            source
                .env
                .insert("OUTPUT_SERVER".to_string(), "airwaves-acarshub".to_string());
            source
                .env
                .insert("OUTPUT_SERVER_PORT".to_string(), "5550".to_string());
            source
                .env
                .insert("OUTPUT_SERVER_MODE".to_string(), "udp".to_string());
            source
                .env
                .insert("QUIET_LOGS".to_string(), "true".to_string());
            source.env.insert(
                "TZ".to_string(),
                env_value(
                    &hub.env,
                    "TZ",
                    source.env.get("TZ").map(String::as_str).unwrap_or("UTC"),
                ),
            );
            if let Some(config) = config {
                let previous = recorded_app_env(config, "acarsdec");
                let existing = env_enabled(&recorded_app_env(config, "acarshub"), "ENABLE_LOCAL_ACARSDEC");
                preserve_decoder_output(&mut source, &previous, existing);
            }
            bundled.push(source);
        }
    }

    if env_enabled(&hub.env, "ENABLE_LOCAL_DUMPVDL2") {
        hub.env
            .insert("ENABLE_VDLM".to_string(), "true".to_string());
        // docker-dumpvdl2 only serves decoded JSON over ZMQ (it ignores
        // SERVER/SERVER_PORT), so the hub has to connect to it.
        let connections = with_connection(
            &env_value(&hub.env, "VDLM_CONNECTIONS", "udp://0.0.0.0:5555"),
            LOCAL_DUMPVDL2_ZMQ,
        );
        hub.env.insert("VDLM_CONNECTIONS".to_string(), connections);

        if let Some(source) = catalog.iter().find(|a| a.id == "dumpvdl2").cloned() {
            let mut source = source;
            source.env.insert(
                "SOAPYSDR".to_string(),
                env_value(&hub.env, "LOCAL_DUMPVDL2_SDR", "driver=rtlsdr"),
            );
            copy_sdr_metadata(&hub.env, "LOCAL_DUMPVDL2_SDR", &mut source.env, "SOAPYSDR");
            source.env.insert(
                "FREQUENCIES".to_string(),
                env_value(
                    &hub.env,
                    "LOCAL_DUMPVDL2_FREQUENCIES",
                    "136.650;136.800;136.975",
                ),
            );
            source.env.insert(
                "FEED_ID".to_string(),
                env_value(&hub.env, "LOCAL_DUMPVDL2_FEED_ID", "airwaves-dumpvdl2"),
            );
            source.env.remove("SERVER");
            source.env.remove("SERVER_PORT");
            source.env.remove("ZMQ_MODE");
            source.env.remove("ZMQ_ENDPOINT");
            source.env.insert(
                "TZ".to_string(),
                env_value(
                    &hub.env,
                    "TZ",
                    source.env.get("TZ").map(String::as_str).unwrap_or("UTC"),
                ),
            );
            bundled.push(source);
        }
    }

    bundled
}

pub async fn migrate_acarsdec_output_policy(state: &AppState) -> Result<(), AppError> {
    use crate::ports::DockerPort;

    let mut config = state.config.edit_config().await?;
    let recorded_ids = recorded_app_ids(&config);
    let acarshub_installed = recorded_ids.iter().any(|id| id == "acarshub");
    let mut changed = false;
    let mut recreate_acarsdec = false;

    if let Some(apps) = config.apps.as_array_mut() {
        for app in apps {
            if app.get("id").and_then(|v| v.as_str()) != Some("acarsdec") {
                continue;
            }

            let Some(env_value) = app.get_mut("env") else {
                continue;
            };
            let mut env: std::collections::HashMap<String, String> =
                serde_json::from_value(env_value.clone()).unwrap_or_default();
            if repair_recorded_acarsdec_output_env(&mut env, acarshub_installed) {
                *env_value =
                    serde_json::to_value(env).map_err(|e| AppError::Internal(e.to_string()))?;
                changed = true;
                recreate_acarsdec = true;
            }
        }
    }

    if !changed {
        return Ok(());
    }

    // Recreate first and record the repair only once the container runs with
    // it: if the pull or recreate fails, the next startup tries again.
    if recreate_acarsdec {
        let catalog = load_catalog().await;
        if let Some(app) = catalog.iter().find(|a| a.id == "acarsdec") {
            let mut app = app.clone();
            for (k, v) in recorded_app_env(&config, "acarsdec") {
                app.env.insert(k, v);
            }
            if let Err(e) = state.docker.install_app(&app).await {
                tracing::warn!(
                    "Could not recreate acarsdec with the repaired output settings; will retry at next start: {}",
                    e
                );
                return Ok(());
            }
        }
    }

    config.save().await?;

    Ok(())
}

pub async fn migrate_sdr_assignment_metadata(state: &AppState) -> Result<(), AppError> {
    use crate::ports::{DockerPort, HardwarePort};

    let mut config = state.config.edit_config().await?;
    let devices = state.hardware.list_sdr_devices()?;
    let mut changed_ids = Vec::new();

    if let Some(apps) = config.apps.as_array_mut() {
        for app in apps {
            let Some(id) = app.get("id").and_then(|v| v.as_str()).map(str::to_string) else {
                continue;
            };
            let Some(env_value) = app.get_mut("env") else {
                continue;
            };
            let mut catalog_app = CatalogApp {
                id: id.clone(),
                env: serde_json::from_value(env_value.clone()).unwrap_or_default(),
                ..Default::default()
            };

            if crate::sdr::enrich_app_sdr_metadata(&mut catalog_app, &devices) {
                *env_value = serde_json::to_value(catalog_app.env)
                    .map_err(|e| AppError::Internal(e.to_string()))?;
                changed_ids.push(id);
            }
        }
    }

    if changed_ids.is_empty() {
        return Ok(());
    }

    changed_ids.sort();
    changed_ids.dedup();
    let config = config.save().await?;

    let catalog = load_catalog().await;
    for id in changed_ids {
        let Some(app) = catalog.iter().find(|a| a.id == id) else {
            continue;
        };
        let mut app = app.clone();
        for (k, v) in recorded_app_env(&config, &id) {
            app.env.insert(k, v);
        }
        if let Err(e) = state.docker.install_app(&app).await {
            tracing::warn!(
                "Migrated SDR metadata for {} but failed to recreate container: {}",
                id,
                e
            );
        }
    }

    Ok(())
}

pub async fn uninstall_app(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _route_edit = crate::routes::EDIT.lock().await;
    let container_name = format!("airwaves-{}", id);
    state.docker.uninstall_app(&container_name).await?;
    if let Err(e) = forget_installed_app(&state, &id).await {
        tracing::warn!("Uninstalled {} but failed to update config: {}", id, e);
    }
    Ok(Json(serde_json::json!({"status": "uninstalled", "id": id})))
}

/// The persisted record of an installed app (stored under config.apps).
/// Includes the resolved env (SDR assignment, frequencies, etc.) so the user's
/// configuration survives reboots and is re-applied if the app is recreated.
fn installed_record(app: &CatalogApp, pinned: bool) -> serde_json::Value {
    serde_json::json!({
        "id": app.id,
        "name": app.name,
        "image": app.image,
        "category": app.category,
        "env": app.env,
        "pinned": pinned,
    })
}

/// The recorded image and pin flag of an installed app, if recorded.
pub fn recorded_app_image(
    config: &crate::domain::AirwavesConfig,
    id: &str,
) -> Option<(String, bool)> {
    let record = config
        .apps
        .as_array()?
        .iter()
        .find(|a| a.get("id").and_then(|v| v.as_str()) == Some(id))?;
    let image = record.get("image")?.as_str()?.to_string();
    let pinned = record.get("pinned").and_then(|v| v.as_bool()).unwrap_or(false);
    Some((image, pinned))
}

/// The persisted env overrides for a recorded app, if any. Used by the
/// reconciler to re-create a missing container with the SAME configuration the
/// user chose (e.g. the assigned SDR), not the bare catalog defaults.
pub fn recorded_app_env(
    config: &crate::domain::AirwavesConfig,
    id: &str,
) -> std::collections::HashMap<String, String> {
    config
        .apps
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|a| a.get("id").and_then(|v| v.as_str()) == Some(id))
                .and_then(|a| a.get("env"))
                .and_then(|e| serde_json::from_value(e.clone()).ok())
        })
        .unwrap_or_default()
}

// Only guarded dedicated clients reach this path. Keep the previous container
// until the new settings are verified on disk. Never record filled coordinates.
async fn install_receiver(
    state: &AppState,
    config: &crate::domain::AirwavesConfig,
    app: &CatalogApp,
    pinned: bool,
    previous: Option<&ContainerInfo>,
) -> Result<ContainerInfo, AppError> {
    let save = async {
        let mut edit = state.config.edit_config().await?;
        upsert_app(&mut edit, app, pinned);
        edit.save_verified().await
    };
    state.docker.replace_receiver(&with_position(app, config), previous, save).await
}

/// Add (or update) an app entry in config.apps.
async fn record_installed_app(
    state: &AppState,
    app: &CatalogApp,
    pinned: bool,
) -> Result<(), AppError> {
    let mut config = state.config.edit_config().await?;
    upsert_app(&mut config, app, pinned);
    config.save().await.map(drop)
}

fn upsert_app(config: &mut crate::domain::AirwavesConfig, app: &CatalogApp, pinned: bool) {
    let mut apps: Vec<serde_json::Value> = match config.apps.take() {
        serde_json::Value::Array(a) => a,
        _ => Vec::new(),
    };
    apps.retain(|e| e.get("id").and_then(|v| v.as_str()) != Some(app.id.as_str()));
    apps.push(installed_record(app, pinned));
    config.apps = serde_json::Value::Array(apps);
}

/// Remove an app entry from config.apps.
async fn forget_installed_app(state: &AppState, id: &str) -> Result<(), AppError> {
    let mut config = state.config.edit_config().await?;
    if let serde_json::Value::Array(mut apps) = config.apps.take() {
        apps.retain(|e| e.get("id").and_then(|v| v.as_str()) != Some(id));
        config.apps = serde_json::Value::Array(apps);
        // Installed again later, it sends nowhere until it is picked again.
        crate::datalink_feed::forget(&mut config, id);
        crate::datalink_feed::apply(&config.save().await?);
    }
    Ok(())
}

/// Returns the list of recorded installed app IDs from config.apps.
pub fn recorded_app_ids(config: &crate::domain::AirwavesConfig) -> Vec<String> {
    match &config.apps {
        serde_json::Value::Array(a) => a
            .iter()
            .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}

fn default_catalog() -> Vec<CatalogApp> {
    let env = |pairs: &[(&str, &str)]| -> std::collections::HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    };

    // Minimal fallback catalog when /etc/airwaves/catalog.json is not present.
    // The full catalog is in the JSON file; this just ensures core apps are available.
    vec![
        CatalogApp {
            id: "ultrafeeder".to_string(),
            name: "ADS-B Ultrafeeder".to_string(),
            description: "All-in-one ADS-B: readsb, tar1090, graphs1090, autogain, multi-feeder"
                .to_string(),
            version: "latest".to_string(),
            category: "decoder".to_string(),
            image: "ghcr.io/sdr-enthusiasts/docker-adsb-ultrafeeder:latest".to_string(),
            icon: None,
            ports: vec![crate::domain::PortBinding {
                container_port: 80,
                host_port: Some(8080),
                protocol: "tcp".to_string(),
            }],
            requires_sdr: true,
            sdr_types: vec![crate::domain::SdrType::RtlSdr],
            ..Default::default()
        },
        CatalogApp {
            id: "acarsdec".to_string(),
            name: "acarsdec".to_string(),
            description: "Multi-channel ACARS decoder".to_string(),
            version: "latest".to_string(),
            category: "decoder".to_string(),
            image: "ghcr.io/sdr-enthusiasts/docker-acarsdec:latest".to_string(),
            icon: None,
            ports: vec![],
            requires_sdr: true,
            sdr_types: vec![
                crate::domain::SdrType::RtlSdr,
                crate::domain::SdrType::Airspy,
            ],
            env: env(&[
                ("SOAPYSDR", "driver=rtlsdr"),
                ("FREQUENCIES", "130.025;130.450;131.125;131.550"),
                ("FEED_ID", "airwaves-acarsdec"),
                ("OUTPUT_SERVER", ""),
                ("OUTPUT_SERVER_PORT", ""),
                ("OUTPUT_SERVER_MODE", ""),
                (ACARSDEC_FORWARD_TO_HUB_KEY, "false"),
                ("QUIET_LOGS", "true"),
                ("TZ", "UTC"),
            ]),
            ..Default::default()
        },
        CatalogApp {
            id: "dumpvdl2".to_string(),
            name: "dumpvdl2".to_string(),
            description: "VDL Mode 2 decoder".to_string(),
            version: "latest".to_string(),
            category: "decoder".to_string(),
            image: "ghcr.io/sdr-enthusiasts/docker-dumpvdl2:latest".to_string(),
            icon: None,
            ports: vec![],
            requires_sdr: true,
            sdr_types: vec![
                crate::domain::SdrType::RtlSdr,
                crate::domain::SdrType::Airspy,
            ],
            env: env(&[
                ("SOAPYSDR", "driver=rtlsdr"),
                ("FREQUENCIES", "136.650;136.800;136.975"),
                ("FEED_ID", "airwaves-dumpvdl2"),
                ("TZ", "UTC"),
            ]),
            ..Default::default()
        },
        CatalogApp {
            id: "dumphfdl".to_string(),
            name: "dumphfdl".to_string(),
            description: "HFDL decoder".to_string(),
            version: "latest".to_string(),
            category: "decoder".to_string(),
            image: "ghcr.io/sdr-enthusiasts/docker-dumphfdl:latest".to_string(),
            icon: None,
            ports: vec![],
            requires_sdr: true,
            sdr_types: vec![
                crate::domain::SdrType::RtlSdr,
                crate::domain::SdrType::Airspy,
                crate::domain::SdrType::AirspyHf,
            ],
            ..Default::default()
        },
        CatalogApp {
            id: "acarshub".to_string(),
            name: "ACARS Hub".to_string(),
            description: "Web-based ACARS/VDL2/HFDL message viewer".to_string(),
            version: "latest".to_string(),
            category: "visualization".to_string(),
            image: "ghcr.io/sdr-enthusiasts/docker-acarshub:latest".to_string(),
            icon: None,
            ports: vec![crate::domain::PortBinding {
                container_port: 80,
                host_port: Some(8900),
                protocol: "tcp".to_string(),
            }],
            requires_sdr: false,
            sdr_types: vec![],
            env: env(&[
                ("TZ", "UTC"),
                ("ENABLE_ACARS", "true"),
                ("ACARS_CONNECTIONS", "udp://0.0.0.0:5550"),
                ("ENABLE_LOCAL_ACARSDEC", "false"),
                ("LOCAL_ACARSDEC_SDR", "driver=rtlsdr"),
                (
                    "LOCAL_ACARSDEC_FREQUENCIES",
                    "130.025;130.450;131.125;131.550",
                ),
                ("LOCAL_ACARSDEC_FEED_ID", "airwaves-acarsdec"),
                ("ENABLE_VDLM", "true"),
                ("VDLM_CONNECTIONS", "udp://0.0.0.0:5555"),
                ("ENABLE_LOCAL_DUMPVDL2", "false"),
                ("LOCAL_DUMPVDL2_SDR", "driver=rtlsdr"),
                ("LOCAL_DUMPVDL2_FREQUENCIES", "136.650;136.800;136.975"),
                ("LOCAL_DUMPVDL2_FEED_ID", "airwaves-dumpvdl2"),
            ]),
            ..Default::default()
        },
        CatalogApp {
            id: "ais-catcher".to_string(),
            name: "AIS-Catcher".to_string(),
            description: "AIS receiver and decoder for ship tracking".to_string(),
            version: "latest".to_string(),
            category: "decoder".to_string(),
            image: "ghcr.io/jvde-github/ais-catcher:latest".to_string(),
            icon: None,
            ports: vec![crate::domain::PortBinding {
                container_port: 8100,
                host_port: Some(8100),
                protocol: "tcp".to_string(),
            }],
            requires_sdr: true,
            sdr_types: vec![
                crate::domain::SdrType::RtlSdr,
                crate::domain::SdrType::Airspy,
            ],
            ..Default::default()
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reinstall_keeps_only_requested_stored_credentials() {
        use std::collections::HashMap;
        let mut update = HashMap::from([("API_KEY".into(), crate::handlers::config::REDACTED.into())]);
        assert!(resolve_install_keys(&mut update, &HashMap::new()).is_err());
        let old = HashMap::from([("API_KEY".into(), "saved".into()), ("TOKEN".into(), "other".into())]);
        resolve_install_keys(&mut update, &old).unwrap();
        assert_eq!(update["API_KEY"], "saved");
        assert!(!update.contains_key("TOKEN"));
    }

    #[test]
    fn settings_shown_with_a_masked_key_are_filled_back_in() {
        use std::collections::HashMap;
        let key = "3f2a9c1e-77b0-4d1a-9b8e-0c5d2e6f1a44";
        let cfg = format!("adsb,aussieadsb.com,41234,beast_reduce_plus_out,uuid={key}");
        let shown = "adsb,aussieadsb.com,41234,beast_reduce_plus_out,uuid=__REDACTED__";
        let saved = HashMap::from([("AUSSIEADSB_KEY".into(), key.to_string()), ("ULTRAFEEDER_CONFIG".into(), cfg.clone())]);
        let mut install = HashMap::from([("ULTRAFEEDER_CONFIG".into(), shown.to_string())]);
        resolve_install_keys(&mut install, &saved).unwrap();
        assert_eq!(install["ULTRAFEEDER_CONFIG"], cfg);
        let mut changed = HashMap::from([("ULTRAFEEDER_CONFIG".into(), shown.replace("aussieadsb.com", "example.org"))]);
        resolve_install_keys(&mut changed, &saved).unwrap();
        assert_eq!(changed["ULTRAFEEDER_CONFIG"], cfg);
        let mut unrelated = HashMap::from([("NEW_FIELD".into(), shown.to_owned())]);
        assert!(resolve_install_keys(&mut unrelated, &saved).is_err());
        let mut fresh = HashMap::from([("ULTRAFEEDER_CONFIG".into(), shown.to_string())]);
        assert!(resolve_install_keys(&mut fresh, &HashMap::new()).is_err());

        let raw = include_str!(
            "../../../../armbian/userpatches/extensions/airwaves-os/config/catalog.json"
        );
        let apps: Vec<CatalogApp> = serde_json::from_str(raw).unwrap();
        let mut app = apps.into_iter().find(|a| a.id == "adsb-networks").unwrap();
        app.env = saved.clone();
        apply_app_overrides(&mut app, HashMap::from([
            ("ULTRAFEEDER_CONFIG".into(), shown.to_string()),
            ("AUSSIEADSB_KEY".into(), crate::handlers::config::REDACTED.into()),
        ]), None);
        assert_eq!(app.env, saved);
    }

    #[test]
    fn baked_catalog_parses() {
        let raw = include_str!(
            "../../../../armbian/userpatches/extensions/airwaves-os/config/catalog.json"
        );
        let apps: Vec<CatalogApp> =
            serde_json::from_str(raw).expect("baked catalog.json failed to parse as CatalogApp");
        assert!(!apps.is_empty());
        for app in &apps {
            assert!(!app.id.is_empty());
            assert!(!app.image.is_empty(), "{}: empty image", app.id);
            // Pinned tags keep installs reproducible; the updater moves them on purpose.
            assert!(
                !app.image.ends_with(":latest") && app.image.contains(':'),
                "{}: image must be pinned to a version tag, got {}",
                app.id,
                app.image
            );
            assert_eq!(
                app.image.rsplit_once(':').map(|(_, t)| t),
                Some(app.version.as_str()),
                "{}: version should match the image tag",
                app.id
            );
        }
    }

    #[test]
    fn baked_catalog_requirements_have_providers() {
        let catalog = baked_catalog();
        for app in &catalog {
            for req in app.requires.iter().chain(&app.optional_inputs) {
                assert!(app.env.contains_key(&req.host_key), "{}: {} not in env", app.id, req.host_key);
                if let Some(pk) = &req.port_key {
                    assert!(app.env.contains_key(pk), "{}: {pk} not in env", app.id);
                }
                assert!(!req.providers.is_empty(), "{}: no providers", app.id);
                for id in &req.providers {
                    let p = catalog.iter().find(|a| &a.id == id).unwrap_or_else(|| panic!("{}: provider {id} not in catalog", app.id));
                    assert!(p.provides.iter().any(|x| x.kind == req.kind), "{}: {id} doesn't provide {}", app.id, req.kind);
                }
            }
        }
        let pw = catalog.iter().find(|a| a.id == "plane-watch").expect("plane-watch");
        assert!(pw.config_fields.iter().any(|f| f.key == "API_KEY" && f.format.as_deref() == Some("uuid")));
    }

    /// Guided setup installs these with nothing but a radio, so each needs a
    /// radio field and defaults for everything else it can't run without.
    #[test]
    fn baked_catalog_decoders_can_be_set_up_from_a_radio() {
        let catalog = baked_catalog();
        for app in catalog.iter().filter(|a| !a.decodes.is_empty()) {
            assert!(app.requires_sdr && !app.sdr_types.is_empty(), "{}: decodes without a radio", app.id);
            for mode in &app.decodes {
                assert!(crate::xng::MODES.contains(&mode.as_str()), "{}: unknown mode {mode}", app.id);
            }
            let radios = app.config_fields.iter().filter(|f| f.kind == "sdr" && f.required);
            assert_eq!(radios.count(), 1, "{}: needs one required radio field", app.id);
            for f in app.config_fields.iter().filter(|f| f.kind != "sdr" && f.required) {
                assert!(!f.default.is_empty(), "{}: {} has no default", app.id, f.key);
            }
        }
        for mode in ["adsb", "uat", "acars", "vdl2", "hfdl", "ais", "sonde"] {
            assert!(catalog.iter().any(|a| a.decodes.iter().any(|m| m == mode)), "no decoder app for {mode}");
        }
    }

    #[test]
    fn baked_catalog_screenshots_and_features_are_consistent() {
        let raw = include_str!(
            "../../../../armbian/userpatches/extensions/airwaves-os/config/catalog.json"
        );
        let apps: Vec<CatalogApp> = serde_json::from_str(raw).unwrap();
        for app in &apps {
            for feature in &app.bundled_features {
                match feature.kind.as_str() {
                    "control_page" => assert!(
                        feature.path.as_deref().is_some_and(|p| p.starts_with('/')),
                        "{}: control_page {} needs a path",
                        app.id,
                        feature.id
                    ),
                    "web_app" => {
                        let port = feature.port.unwrap_or_else(|| {
                            panic!("{}: web_app {} needs a port", app.id, feature.id)
                        });
                        assert!(
                            app.ports.iter().any(|p| p.host_port == Some(port)),
                            "{}: web_app {} port {} is not published",
                            app.id,
                            feature.id,
                            port
                        );
                    }
                    _ => {}
                }
            }
            for shot in &app.screenshots {
                // Bundled shots ship with the control app under /app-screenshots/<id>/.
                assert!(
                    shot.src
                        .starts_with(&format!("/app-screenshots/{}/", app.id))
                        || shot.src.starts_with("https://"),
                    "{}: screenshot {} must be /app-screenshots/{}/... or https",
                    app.id,
                    shot.src,
                    app.id
                );
                assert!(
                    !shot.caption.trim().is_empty(),
                    "{}: screenshot without caption",
                    app.id
                );
                if let Some(feature) = &shot.feature {
                    assert!(
                        app.bundled_features.iter().any(|f| &f.id == feature),
                        "{}: screenshot {} names unknown feature {}",
                        app.id,
                        shot.src,
                        feature
                    );
                }
            }
        }
    }

    fn baked_catalog() -> Vec<CatalogApp> {
        serde_json::from_str(include_str!(
            "../../../../armbian/userpatches/extensions/airwaves-os/config/catalog.json"
        ))
        .unwrap()
    }

    #[test]
    fn validate_ingest_references_and_hide_unverified_actions() {
        let mut apps = baked_catalog();
        for (id, protocol, port) in [
            ("acarsdec", "udp", 5550),
            ("acars-router", "udp", 5550),
            ("dumpvdl2", "udp", 5552),
            ("dumphfdl", "tcp", 5556),
        ] {
            let app = apps.iter().find(|a| a.id == id).unwrap();
            let f = app.suggested_feeds.iter().find(|f| f.host == "feed.airframes.io").unwrap();
            assert_eq!((f.protocol.as_str(), f.port, f.enabled), (protocol, port, false));
        }
        // Simulate the misleading shared endpoint in an older catalog.
        let ais = apps.iter_mut().find(|a| a.id == "ais-catcher").unwrap();
        let mut old = ais.suggested_feeds[0].clone();
        old.id = "marinetraffic-ais-catcher".into();
        ais.suggested_feeds.push(old);
        let visible = supported_catalog(apps);
        assert!(require_supported_app("satdump").is_err());
        assert!(visible.iter().all(|a| a.id != "satdump"));
        let mut feeds = visible.iter().flat_map(|a| &a.suggested_feeds);
        assert!(feeds.clone().any(|f| f.id == "acarshub-dumpvdl2" && f.port == 5555));
        assert!(!feeds.any(|f| f.host == "feed.airframes.io" || f.id.starts_with("marinetraffic-")));
    }

    #[test]
    fn acarsdec_extra_args_are_one_word() {
        // docker-acarsdec passes ACARSDEC_COMMAND_EXTRA as a single argument,
        // so "--output json:..." reaches acarsdec as one unknown option.
        for app in baked_catalog() {
            if let Some(extra) = app.env.get("ACARSDEC_COMMAND_EXTRA") {
                assert!(
                    !extra.trim().contains(char::is_whitespace),
                    "{}: ACARSDEC_COMMAND_EXTRA must not contain spaces: {extra}",
                    app.id
                );
            }
        }
    }

    #[test]
    fn repair_joins_recorded_acarsdec_output_option() {
        let mut env = acarsdec_app(&[(
            "ACARSDEC_COMMAND_EXTRA",
            "--output json:udp:host=airwaves-manager,port=5555",
        )])
        .env;

        assert!(repair_recorded_acarsdec_output_env(&mut env, false));
        assert_eq!(
            env.get("ACARSDEC_COMMAND_EXTRA").map(String::as_str),
            Some("--output=json:udp:host=airwaves-manager,port=5555")
        );
    }

    #[test]
    fn acarshub_bundle_reads_local_dumpvdl2_over_zmq() {
        let catalog = baked_catalog();
        let mut hub = catalog.iter().find(|a| a.id == "acarshub").unwrap().clone();
        hub.env
            .insert("ENABLE_LOCAL_DUMPVDL2".to_string(), "true".to_string());

        let bundled = prepare_acarshub_bundle(&catalog, &mut hub, None);
        let vdl2 = bundled.iter().find(|a| a.id == "dumpvdl2").unwrap();

        assert_eq!(
            hub.env.get("VDLM_CONNECTIONS").map(String::as_str),
            Some("udp://0.0.0.0:5555,zmq://airwaves-dumpvdl2:5555")
        );
        assert!(!vdl2.env.contains_key("SERVER"));
        assert!(!vdl2.env.contains_key("SERVER_PORT"));

        // Saving again does not add the connection twice.
        prepare_acarshub_bundle(&catalog, &mut hub, None);
        assert_eq!(
            hub.env.get("VDLM_CONNECTIONS").map(String::as_str),
            Some("udp://0.0.0.0:5555,zmq://airwaves-dumpvdl2:5555")
        );
    }

    fn acarsdec_app(env: &[(&str, &str)]) -> CatalogApp {
        let mut app = CatalogApp {
            id: "acarsdec".to_string(),
            ..Default::default()
        };
        for (key, value) in env {
            app.env.insert((*key).to_string(), (*value).to_string());
        }
        app
    }

    #[test]
    fn hub_refresh_preserves_paused_and_removed_decoder_outputs() {
        let mut app = acarsdec_app(&[
            (ACARSDEC_FORWARD_TO_HUB_KEY, "true"),
            ("OUTPUT_SERVER", "airwaves-acarshub"),
            ("OUTPUT_SERVER_PORT", "5550"),
            ("OUTPUT_SERVER_MODE", "udp"),
        ]);
        let mut previous = app.env.clone();
        previous.insert(crate::routes::acars::PAUSED.into(), "true".into());
        preserve_decoder_output(&mut app, &previous, true);
        configure_acarsdec_output_policy(&mut app, false).unwrap();
        assert!(!repair_recorded_acarsdec_output_env(&mut app.env, false));
        assert_eq!(app.env, previous);
        app.env.remove(crate::routes::acars::PAUSED);
        assert!(configure_acarsdec_output_policy(&mut app, false).is_err());
        previous.remove(crate::routes::acars::PAUSED);
        clear_acarsdec_local_hub_output(&mut previous);
        preserve_decoder_output(&mut app, &previous, true);
        assert_eq!(app.env, previous);
    }

    #[test]
    fn acarsdec_policy_clears_implicit_local_hub_output() {
        let mut app = acarsdec_app(&[
            ("OUTPUT_SERVER", "airwaves-acarshub"),
            ("OUTPUT_SERVER_PORT", "5550"),
            ("OUTPUT_SERVER_MODE", "tcp"),
        ]);

        configure_acarsdec_output_policy(&mut app, false).unwrap();

        assert_eq!(app.env.get("OUTPUT_SERVER").map(String::as_str), Some(""));
        assert_eq!(
            app.env.get("OUTPUT_SERVER_PORT").map(String::as_str),
            Some("")
        );
        assert_eq!(
            app.env.get("OUTPUT_SERVER_MODE").map(String::as_str),
            Some("")
        );
        assert_eq!(
            app.env.get(ACARSDEC_FORWARD_TO_HUB_KEY).map(String::as_str),
            Some("false")
        );
    }

    #[test]
    fn acarsdec_policy_requires_installed_hub_for_local_forwarding() {
        let mut app = acarsdec_app(&[(ACARSDEC_FORWARD_TO_HUB_KEY, "true")]);

        assert!(configure_acarsdec_output_policy(&mut app, false).is_err());
    }

    #[test]
    fn acarsdec_policy_enables_explicit_local_hub_forwarding() {
        let mut app = acarsdec_app(&[(ACARSDEC_FORWARD_TO_HUB_KEY, "true")]);

        configure_acarsdec_output_policy(&mut app, true).unwrap();

        assert_eq!(
            app.env.get("OUTPUT_SERVER").map(String::as_str),
            Some("airwaves-acarshub")
        );
        assert_eq!(
            app.env.get("OUTPUT_SERVER_PORT").map(String::as_str),
            Some("5550")
        );
        assert_eq!(
            app.env.get("OUTPUT_SERVER_MODE").map(String::as_str),
            Some("udp")
        );
    }

    #[test]
    fn acarsdec_policy_preserves_custom_output_target() {
        let mut app = acarsdec_app(&[
            ("OUTPUT_SERVER", "feed.example.net"),
            ("OUTPUT_SERVER_PORT", "5550"),
            ("OUTPUT_SERVER_MODE", "tcp"),
        ]);

        configure_acarsdec_output_policy(&mut app, false).unwrap();

        assert_eq!(
            app.env.get("OUTPUT_SERVER").map(String::as_str),
            Some("feed.example.net")
        );
        assert_eq!(
            app.env.get("OUTPUT_SERVER_MODE").map(String::as_str),
            Some("tcp")
        );
    }
}
