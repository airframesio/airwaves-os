use axum::extract::State;
use axum::Json;

use crate::domain::{DecodedMessage, ForwardingConfig, ForwardingMode, ForwardingStats};
use crate::ports::ConfigPort;
use crate::ws::Event;
use crate::{AppError, AppState};

/// Receive messages from remote nodes (ingest endpoint)
/// Called by secondary nodes forwarding their decoded data
pub async fn ingest_messages(
    State(state): State<AppState>,
    Json(messages): Json<Vec<DecodedMessage>>,
) -> Result<Json<serde_json::Value>, AppError> {
    if crate::fleet_vpn::policy().is_some() {
        return Err(AppError::BadRequest("VPN fleets only accept messages from paired devices.".into()));
    }
    receive(&state, messages)
}

pub(crate) fn receive(state: &AppState, messages: Vec<DecodedMessage>) -> Result<Json<serde_json::Value>, AppError> {
    let count = messages.len();

    // Update stats
    {
        let mut stats = state.forwarding_stats.lock().unwrap_or_else(|e| e.into_inner());
        stats.messages_received += count as u64;
        stats.last_received = Some(chrono::Utc::now().to_rfc3339());
    }

    // Broadcast received messages to local WebSocket clients
    for msg in &messages {
        crate::message_stats::record(&msg.decoder, &msg.message_type, 1);
        crate::message_stats::record_signal(&msg.decoder, msg.signal_level);
        let _ = state.events_tx.send(Event::MessageReceived {
            source_node: msg.source_node.clone(),
            decoder: msg.decoder.clone(),
            message_type: msg.message_type.clone(),
        });
    }

    // Store in message buffer for the UI
    {
        let mut buffer = state.message_buffer.lock().unwrap_or_else(|e| e.into_inner());
        for msg in messages {
            buffer.push_back(msg);
            if buffer.len() > 1000 {
                buffer.pop_front();
            }
        }
    }

    Ok(Json(serde_json::json!({
        "status": "accepted",
        "count": count,
    })))
}

/// Get recent messages (from local decoders + forwarded from peers)
pub async fn get_messages(
    State(state): State<AppState>,
) -> Result<Json<Vec<DecodedMessage>>, AppError> {
    let buffer = state.message_buffer.lock().unwrap_or_else(|e| e.into_inner());
    let messages: Vec<DecodedMessage> = buffer.iter().cloned().collect();
    Ok(Json(messages))
}

#[derive(Debug, serde::Deserialize)]
pub struct StatsQuery {
    /// Minutes of history (default 1440, the whole day kept).
    pub minutes: Option<i64>,
    /// Minutes per chart bucket (default 60).
    pub bucket: Option<i64>,
}

/// Message counts and rates: GET /api/v1/messages/stats?minutes=1440&bucket=60
pub async fn get_message_stats(
    axum::extract::Query(q): axum::extract::Query<StatsQuery>,
) -> Json<crate::message_stats::StatsResponse> {
    Json(crate::message_stats::snapshot(
        q.minutes.unwrap_or(crate::message_stats::HISTORY_MINUTES),
        q.bucket.unwrap_or(60),
    ))
}

/// Get forwarding configuration
pub async fn get_forwarding_config(
    State(state): State<AppState>,
) -> Result<Json<ForwardingConfig>, AppError> {
    let config = state.config.read_config().await?;
    let fwd: ForwardingConfig = config
        .apps
        .get("forwarding")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or(ForwardingConfig {
            persist_queue: false,
            enabled: false,
            target_ip: String::new(),
            target_port: 8080,
            mode: ForwardingMode::Disabled,
            decoders: vec![],
        });
    let mut fwd = fwd;
    if crate::fleet_vpn::policy().is_some() != (fwd.target_ip == crate::fleet_feed::TARGET) {
        fwd.enabled = false;
        fwd.mode = ForwardingMode::Disabled;
    }
    Ok(Json(fwd))
}

/// Update forwarding configuration
pub async fn set_forwarding_config(
    State(state): State<AppState>,
    Json(fwd): Json<ForwardingConfig>,
) -> Result<Json<serde_json::Value>, AppError> {
    let policy = crate::fleet_vpn::policy();
    let via_vpn = fwd.target_ip == crate::fleet_feed::TARGET;
    let secondary = matches!(&policy, Some(p) if !p.is_empty() && p != "self");
    if fwd.enabled && (policy.is_some() || via_vpn) && !(via_vpn && secondary) {
        return Err(AppError::BadRequest("Only a VPN secondary can forward to its trusted primary.".into()));
    }
    let _settings = crate::fleet_feed::SETTINGS.lock().await;
    let mut config = state.config.edit_config().await?;

    let fwd_value = serde_json::to_value(&fwd)?;
    if let Some(obj) = config.apps.as_object_mut() {
        obj.insert("forwarding".to_string(), fwd_value);
    } else {
        let mut obj = serde_json::Map::new();
        obj.insert("forwarding".to_string(), fwd_value);
        config.apps = serde_json::Value::Object(obj);
    }

    config.save().await?;

    crate::fleet_feed::configure(&fwd);
    // Notify the forwarding service to reconfigure
    let _ = state.events_tx.send(Event::ForwardingConfigChanged);

    Ok(Json(serde_json::json!({"status": "updated"})))
}

/// Get forwarding stats
pub async fn get_forwarding_stats(
    State(state): State<AppState>,
) -> Result<Json<ForwardingStats>, AppError> {
    let stats = state
        .forwarding_stats
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    Ok(Json(stats))
}

/// Whether test-only endpoints are on: `AIRWAVES_DEMO=1` (or true/yes/on)
/// in the manager's environment. Off on devices.
pub fn demo_mode() -> bool {
    std::env::var("AIRWAVES_DEMO")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

/// Generate simulated messages for testing the forwarding pipeline.
/// POST /api/v1/messages/simulate - injects fake decoded messages as if
/// they came from a secondary node, populating the message buffer and
/// triggering WebSocket events. Only with `AIRWAVES_DEMO` set: a device must
/// never show made-up messages next to real ones.
pub async fn simulate_messages(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, AppError> {
    if !demo_mode() {
        return Err(AppError::NotFound(
            "Simulated messages are only available when the manager runs with AIRWAVES_DEMO=1".into(),
        ));
    }
    use rand::Rng;
    let mut rng = rand::rng();

    let decoders = [
        ("readsb", "adsb", "1090 MHz"),
        ("acarsdec", "acars", "131.550 MHz"),
        ("dumpvdl2", "vdl2", "136.975 MHz"),
        ("ais-catcher", "ais", "162.025 MHz"),
    ];

    let callsigns = ["UAL123", "DAL456", "AAL789", "SWA321", "JBU567", "VSFIN", "GBHKP"];
    let node_names = ["airwaves-remote-1", "airwaves-attic", "airwaves-rooftop"];

    let mut messages = Vec::new();
    for _ in 0..5 {
        let (decoder, msg_type, freq) = decoders[rng.random_range(0..decoders.len())];
        let callsign = callsigns[rng.random_range(0..callsigns.len())];
        let node = node_names[rng.random_range(0..node_names.len())];

        let raw = match msg_type {
            "adsb" => format!("DF:17 CA:5 ICAO:{:06X} TC:11 Alt:{} Lat:{:.4} Lon:{:.4}",
                rng.random_range(0xA00000u32..0xAFFFFFu32),
                rng.random_range(1000..41000),
                37.0 + rng.random_range(0.0f64..1.0),
                -122.0 - rng.random_range(0.0f64..1.0)),
            "acars" => format!("ACARS mode:2 label:H1 blk:{} ack:! tail:{} msg:{}",
                rng.random_range(1..9), callsign,
                ["POSRPT", "WXRPT", "OOOI", "FREETEXT"][rng.random_range(0..4)]),
            "vdl2" => format!("VDL2 freq:{} src:{} dst:ATLTWXA msg:CPDLC WILCO",
                freq, callsign),
            "ais" => format!("AIS type:1 MMSI:{:09} nav:0 speed:{:.1} course:{:.1} lat:{:.4} lon:{:.4}",
                rng.random_range(200000000u32..799999999u32),
                rng.random_range(0.0f64..25.0),
                rng.random_range(0.0f64..360.0),
                37.0 + rng.random_range(0.0f64..1.0),
                -122.0 - rng.random_range(0.0f64..1.0)),
            _ => "unknown".to_string(),
        };

        messages.push(DecodedMessage {
            id: crate::event_id::fresh(decoder, node, "demo"),
            timestamp: chrono::Utc::now().to_rfc3339(),
            source_node: node.to_string(),
            decoder: decoder.to_string(),
            message_type: msg_type.to_string(),
            frequency: Some(freq.to_string()),
            signal_level: Some(-(rng.random_range(5.0f64..35.0))),
            raw,
            metadata: serde_json::Value::Null,
        });
    }

    let count = messages.len();

    // Inject into the message buffer (same path as real ingest)
    {
        let mut stats = state.forwarding_stats.lock().unwrap_or_else(|e| e.into_inner());
        stats.messages_received += count as u64;
        stats.last_received = Some(chrono::Utc::now().to_rfc3339());
    }

    for msg in &messages {
        crate::message_stats::record(&msg.decoder, &msg.message_type, 1);
        crate::message_stats::record_signal(&msg.decoder, msg.signal_level);
        let _ = state.events_tx.send(crate::ws::Event::MessageReceived {
            source_node: msg.source_node.clone(),
            decoder: msg.decoder.clone(),
            message_type: msg.message_type.clone(),
        });
    }

    {
        let mut buffer = state.message_buffer.lock().unwrap_or_else(|e| e.into_inner());
        for msg in messages {
            buffer.push_back(msg);
            if buffer.len() > 1000 {
                buffer.pop_front();
            }
        }
    }

    Ok(Json(serde_json::json!({
        "status": "simulated",
        "count": count,
    })))
}

/// Update only the local checkpoint setting under the config edit lock.
pub async fn checkpoint(
    State(state): State<AppState>,
    Json(enabled): Json<bool>,
) -> Result<Json<ForwardingConfig>, AppError> {
    let _settings = crate::fleet_feed::SETTINGS.lock().await;
    let mut config = state.config.edit_config().await?;
    let mut fwd: ForwardingConfig = serde_json::from_value(config.apps["forwarding"].clone())?;
    if !matches!(crate::fleet_vpn::policy(), Some(p) if !p.is_empty() && p != "self")
        || !fwd.enabled || fwd.target_ip != crate::fleet_feed::TARGET
        || fwd.mode == ForwardingMode::Disabled
    {
        return Err(AppError::BadRequest("Enable forwarding on a VPN secondary first.".into()));
    }
    fwd.persist_queue = enabled;
    config.apps["forwarding"]["persist_queue"] = serde_json::json!(enabled);
    config.save().await?;
    crate::fleet_feed::set_persistence(enabled);
    Ok(Json(fwd))
}
