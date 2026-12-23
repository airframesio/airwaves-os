use axum::extract::{Path, State};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::domain::{AirwavesConfig, SdrDevice};
use crate::ports::{ConfigPort, HardwarePort};
use crate::{AppError, AppState};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct SdrDeviceOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    serial: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateSdrDeviceRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    serial: Option<String>,
}

fn clean_optional(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn sdr_device_overrides(
    config: &AirwavesConfig,
) -> std::collections::HashMap<String, SdrDeviceOverride> {
    config
        .hardware
        .get("sdr_devices")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

pub(crate) fn apply_sdr_overrides(devices: &mut [SdrDevice], config: &AirwavesConfig) {
    let overrides = sdr_device_overrides(config);
    for device in devices {
        if let Some(override_config) = overrides.get(&device.id) {
            if let Some(name) = override_config.name.as_ref() {
                device.name = name.clone();
                device.configured_name = Some(name.clone());
            }
            if let Some(serial) = override_config.serial.as_ref() {
                device.configured_serial = Some(serial.clone());
            }
        }
    }
}

fn ensure_object(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    value
        .as_object_mut()
        .expect("value was normalized to object")
}

fn set_or_remove_string(object: &mut Map<String, Value>, key: &str, value: Option<String>) {
    if let Some(value) = value {
        object.insert(key.to_string(), Value::String(value));
    } else {
        object.remove(key);
    }
}

pub async fn list_devices(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::domain::UsbDevice>>, AppError> {
    let devices = state.hardware.list_usb_devices()?;
    Ok(Json(devices))
}

pub async fn list_sdr(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::domain::SdrDevice>>, AppError> {
    let mut devices = state.hardware.list_sdr_devices()?;
    if let Ok(config) = state.config.read_config().await {
        crate::sdr::annotate_sdr_devices(&mut devices, &config);
        apply_sdr_overrides(&mut devices, &config);
    }
    Ok(Json(devices))
}

pub async fn update_sdr(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    Json(request): Json<UpdateSdrDeviceRequest>,
) -> Result<Json<SdrDevice>, AppError> {
    let physical_devices = state.hardware.list_sdr_devices()?;
    if !physical_devices.iter().any(|device| device.id == device_id) {
        return Err(AppError::NotFound(format!(
            "SDR device {device_id} is not currently connected"
        )));
    }

    let mut config = state.config.edit_config().await?;
    let name = clean_optional(request.name);
    let serial = clean_optional(request.serial);

    let hardware = ensure_object(&mut config.hardware);
    let sdr_devices = hardware
        .entry("sdr_devices".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let sdr_devices = ensure_object(sdr_devices);
    let entry = sdr_devices
        .entry(device_id.clone())
        .or_insert_with(|| Value::Object(Map::new()));
    let entry = ensure_object(entry);

    set_or_remove_string(entry, "name", name);
    set_or_remove_string(entry, "serial", serial);

    if entry.is_empty() {
        sdr_devices.remove(&device_id);
    }

    let config = config.save().await?;

    let mut devices = state.hardware.list_sdr_devices()?;
    crate::sdr::annotate_sdr_devices(&mut devices, &config);
    apply_sdr_overrides(&mut devices, &config);

    let device = devices
        .into_iter()
        .find(|device| device.id == device_id)
        .ok_or_else(|| AppError::NotFound(format!("SDR device {device_id} disappeared")))?;

    let _ = state.events_tx.send(crate::ws::Event::SdrDeviceChanged {
        action: "updated".to_string(),
        device_id,
    });

    Ok(Json(device))
}

#[derive(Debug, Deserialize)]
pub struct SetSdrModelRequest {
    /// A catalog model id sharing the radio's USB ids; null or "" goes back
    /// to detection.
    #[serde(default)]
    model: Option<String>,
}

/// PUT /api/v1/hardware/sdr/{id}/model: say which model a radio is, for
/// models USB can't tell apart (Airspy R2 and Mini). Kept by serial, so it
/// follows the radio to another port.
pub async fn set_sdr_model(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    Json(request): Json<SetSdrModelRequest>,
) -> Result<Json<SdrDevice>, AppError> {
    let physical = state.hardware.list_sdr_devices()?;
    let device = physical
        .iter()
        .find(|d| d.id == device_id)
        .ok_or_else(|| AppError::NotFound(format!("SDR device {device_id} is not currently connected")))?;
    let model = clean_optional(request.model);
    if let Some(m) = model.as_deref() {
        let fits = crate::sdr_models::alternatives(device.vendor_id, device.product_id)
            .iter()
            .any(|a| a.id == m);
        if !fits {
            return Err(AppError::BadRequest(format!(
                "{m} isn't a model with this radio's USB id"
            )));
        }
    }
    let key = crate::sdr_models::choice_key(device.serial.as_deref(), &device.id);

    let mut config = state.config.edit_config().await?;
    let hardware = ensure_object(&mut config.hardware);
    let models = hardware
        .entry("sdr_models".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let models = ensure_object(models);
    set_or_remove_string(models, &key, model);
    if models.is_empty() {
        hardware.remove("sdr_models");
    }
    let config = config.save().await?;
    crate::sdr_models::load_choices(&config);

    let mut devices = state.hardware.list_sdr_devices()?;
    crate::sdr::annotate_sdr_devices(&mut devices, &config);
    apply_sdr_overrides(&mut devices, &config);
    let device = devices
        .into_iter()
        .find(|d| d.id == device_id)
        .ok_or_else(|| AppError::NotFound(format!("SDR device {device_id} disappeared")))?;
    let _ = state.events_tx.send(crate::ws::Event::SdrDeviceChanged {
        action: "updated".to_string(),
        device_id,
    });
    Ok(Json(device))
}

// ---------------------------------------------------------------------------
// Radio settings (bias tee, gain stages, filter, antenna, notches) and the
// SDRplay API license. See `crate::radio_settings`.

/// Re-create xng when it is installed, so new radio settings take effect.
fn restart_xng(state: &AppState, config: &AirwavesConfig) -> Vec<String> {
    let id = crate::xng::APP_ID.to_string();
    if !crate::handlers::apps::recorded_app_ids(config).contains(&id) {
        return Vec::new();
    }
    let st = state.clone();
    let app = id.clone();
    tokio::spawn(async move {
        if let Err(e) =
            crate::handlers::apps::reapply_app(&st, &app, std::collections::HashMap::new(), None).await
        {
            tracing::warn!("Radio settings changed, but re-creating {app} failed: {e}");
        }
    });
    vec![id]
}

fn sdrplay_license_view(config: &AirwavesConfig) -> Value {
    serde_json::json!({
        "accepted": crate::radio_settings::sdrplay_license_accepted(config),
        "url": crate::radio_settings::SDRPLAY_LICENSE_URL,
        "min_xng": format!(
            "{}.{}.{}",
            crate::xng::SDRPLAY_XNG.0,
            crate::xng::SDRPLAY_XNG.1,
            crate::xng::SDRPLAY_XNG.2
        ),
    })
}

/// GET /api/v1/hardware/sdr/settings: every radio's saved settings, by
/// serial (else radio id), and whether SDRplay's license was accepted.
pub async fn list_sdr_settings(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let config = state.config.read_config().await?;
    Ok(Json(serde_json::json!({
        "radios": crate::radio_settings::all(&config),
        "sdrplay_license": sdrplay_license_view(&config),
        "converter_presets": crate::radio_settings::CONVERTER_PRESETS
            .iter()
            .map(|(name, mhz)| serde_json::json!({ "name": name, "offset_mhz": mhz }))
            .collect::<Vec<_>>(),
        "offset_min_xng": {
            "airspy": format!("{}.{}.{}", crate::xng::OFFSET_NATIVE_XNG.0, crate::xng::OFFSET_NATIVE_XNG.1, crate::xng::OFFSET_NATIVE_XNG.2),
            "other": format!("{}.{}.{}", crate::xng::OFFSET_SOAPY_XNG.0, crate::xng::OFFSET_SOAPY_XNG.1, crate::xng::OFFSET_SOAPY_XNG.2),
        },
        "ppm_max": crate::radio_settings::MAX_PPM,
        "ppm_min_xng": {
            "airspy": format!("{}.{}.{}", crate::xng::PPM_AIRSPY_XNG.0, crate::xng::PPM_AIRSPY_XNG.1, crate::xng::PPM_AIRSPY_XNG.2),
            "hackrf": format!("{}.{}.{}", crate::xng::PPM_HACKRF_XNG.0, crate::xng::PPM_HACKRF_XNG.1, crate::xng::PPM_HACKRF_XNG.2),
        },
    })))
}

/// PUT /api/v1/hardware/sdr/{id}/settings: save a radio's settings (the
/// whole set; an empty body goes back to the defaults). xng is re-created
/// so they take effect.
pub async fn set_sdr_settings(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    Json(settings): Json<crate::radio_settings::RadioSettings>,
) -> Result<Json<Value>, AppError> {
    let before = state.config.read_config().await?;
    let mut devices = state.hardware.list_sdr_devices()?;
    crate::sdr::annotate_sdr_devices(&mut devices, &before);
    apply_sdr_overrides(&mut devices, &before);
    let device = devices
        .iter()
        .find(|d| d.id == device_id)
        .ok_or_else(|| AppError::NotFound(format!("SDR device {device_id} is not currently connected")))?;
    let model = crate::sdr_models::for_device(device);
    let controls = model.controls.clone().unwrap_or_default();
    settings.validate(&controls).map_err(AppError::BadRequest)?;
    if settings.ppm.is_some() && crate::xng::ppm_min_xng(&device.device_type).is_none() {
        return Err(AppError::BadRequest("The Airspy HF+ has no frequency correction".into()));
    }
    let key = crate::radio_settings::key_for(device);

    let mut config = state.config.edit_config().await?;
    let hardware = ensure_object(&mut config.hardware);
    let all = hardware
        .entry(crate::radio_settings::SETTINGS_KEY.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let all = ensure_object(all);
    if settings.is_empty() {
        all.remove(&key);
    } else {
        all.insert(
            key.clone(),
            serde_json::to_value(&settings).map_err(|e| AppError::Internal(e.to_string()))?,
        );
    }
    if all.is_empty() {
        hardware.remove(crate::radio_settings::SETTINGS_KEY);
    }
    let config = config.save().await?;
    crate::radio_settings::load_offsets(&config);
    let restarting = restart_xng(&state, &config);
    let _ = state.events_tx.send(crate::ws::Event::SdrDeviceChanged {
        action: "updated".to_string(),
        device_id: device_id.clone(),
    });
    Ok(Json(serde_json::json!({
        "key": key,
        "model": model.id,
        "settings": settings,
        "restarting": restarting,
    })))
}

/// Set (or clear) the converter offset of radios by settings key, keeping
/// their other settings. Used when an offset was typed onto xng's radio
/// record on the app's settings page.
pub(crate) async fn save_radio_offsets(
    state: &AppState,
    offsets: &[(String, Option<f64>)],
) -> Result<AirwavesConfig, AppError> {
    // Typed records name the radio as xng does; keep the offset under the
    // radio's own settings key.
    let devices = {
        let before = state.config.read_config().await?;
        let mut devices = state.hardware.list_sdr_devices().unwrap_or_default();
        crate::sdr::annotate_sdr_devices(&mut devices, &before);
        apply_sdr_overrides(&mut devices, &before);
        devices
    };
    let mut config = state.config.edit_config().await?;
    let mut all = crate::radio_settings::all(&config);
    for (key, offset) in offsets {
        let key = &crate::radio_settings::record_key_for(key, &devices);
        let mut s = all.remove(key).unwrap_or_default();
        s.offset_mhz = *offset;
        crate::radio_settings::RadioSettings {
            offset_mhz: s.offset_mhz,
            ..Default::default()
        }
        .validate(&Default::default())
        .map_err(AppError::BadRequest)?;
        tracing::info!("Radio {key}: frequency offset {offset:?} MHz (typed on xng's radio record)");
        if !s.is_empty() {
            all.insert(key.clone(), s);
        }
    }
    let hardware = ensure_object(&mut config.hardware);
    if all.is_empty() {
        hardware.remove(crate::radio_settings::SETTINGS_KEY);
    } else {
        hardware.insert(
            crate::radio_settings::SETTINGS_KEY.to_string(),
            serde_json::to_value(&all).map_err(|e| AppError::Internal(e.to_string()))?,
        );
    }
    let config = config.save().await?;
    crate::radio_settings::load_offsets(&config);
    Ok(config)
}

#[derive(Debug, Deserialize)]
pub struct SdrplayLicenseRequest {
    accepted: bool,
}

/// PUT /api/v1/hardware/sdrplay-license: accept (or withdraw) SDRplay's API
/// license. Once accepted, xng downloads SDRplay's API from sdrplay.com on
/// this device and runs SDRplay radios.
pub async fn set_sdrplay_license(
    State(state): State<AppState>,
    Json(request): Json<SdrplayLicenseRequest>,
) -> Result<Json<Value>, AppError> {
    let mut config = state.config.edit_config().await?;
    let hardware = ensure_object(&mut config.hardware);
    if request.accepted {
        hardware.insert(
            crate::radio_settings::SDRPLAY_LICENSE_KEY.to_string(),
            Value::Bool(true),
        );
    } else {
        hardware.remove(crate::radio_settings::SDRPLAY_LICENSE_KEY);
    }
    let config = config.save().await?;
    crate::radio_settings::load_offsets(&config);
    let restarting = restart_xng(&state, &config);
    let mut view = sdrplay_license_view(&config);
    view["restarting"] = serde_json::json!(restarting);
    Ok(Json(view))
}
