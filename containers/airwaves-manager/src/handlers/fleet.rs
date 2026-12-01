use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::ports::ConfigPort;
use crate::{AppError, AppState};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FleetNode {
    pub id: String,
    pub name: String,
    pub hostname: String,
    pub ip: String,
    pub status: String,
    pub role: String,
    pub mode: String,
    #[serde(default)]
    pub forwarding_target: Option<String>,
    pub last_seen: String,
    /// Live health from the node's `/api/v1/system/overview` (info, stats,
    /// containers, hardware). Not stored with the peer list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overview: Option<serde_json::Value>,
    /// Decoded messages per minute (last few minutes), from
    /// `/api/v1/messages/stats`; None when the node doesn't report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages_per_minute: Option<f64>,
    /// Messages per 5 minutes over the last hour, oldest first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_series: Option<Vec<u64>>,
}

#[derive(Debug, Serialize)]
pub struct FleetStatus {
    pub local_node: FleetNode,
    pub peers: Vec<FleetNode>,
}

/// Get fleet status: this node + any configured peers
pub async fn get_fleet(State(state): State<AppState>) -> Result<Json<FleetStatus>, AppError> {
    let config = state.config.read_config().await?;
    let sys_info = {
        use crate::ports::SystemPort;
        state.system.get_info()?
    };

    // This device: the same overview and message rate a peer would report.
    let overview = crate::handlers::system::get_overview(State(state.clone()))
        .await
        .ok()
        .and_then(|Json(o)| serde_json::to_value(o).ok());
    let (rate, series) = message_activity(
        serde_json::to_value(crate::message_stats::snapshot(60, 5)).unwrap_or_default(),
    );
    let local_node = FleetNode {
        id: config.device.id.clone(),
        name: config.device.name.clone(),
        hostname: sys_info.hostname.clone(),
        ip: get_primary_ip(),
        status: "online".to_string(),
        role: "primary".to_string(),
        mode: "standalone".to_string(),
        forwarding_target: None,
        last_seen: chrono::Utc::now()
            .format("%Y-%m-%d %H:%M:%S UTC")
            .to_string(),
        overview,
        messages_per_minute: rate,
        message_series: series,
    };

    // Read configured peers from config
    let peers: Vec<FleetNode> = config
        .apps
        .get("fleet_peers")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    // Ask every peer at once, so one slow device doesn't hold up the page.
    let live_peers = futures::future::join_all(peers.into_iter().map(refresh_peer)).await;

    Ok(Json(FleetStatus {
        local_node,
        peers: live_peers,
    }))
}

#[derive(Deserialize)]
pub struct PairRequest {
    pub ip: String,
    pub name: Option<String>,
}

/// Pair with a remote Airwaves OS node
pub async fn pair_node(
    State(state): State<AppState>,
    Json(req): Json<PairRequest>,
) -> Result<Json<FleetNode>, AppError> {
    // Probe the remote node
    let reachable = probe_peer(&req.ip).await;
    if !reachable {
        return Err(AppError::BadRequest(format!(
            "Cannot reach Airwaves OS at {}",
            req.ip
        )));
    }

    // Fetch remote node info
    let remote_info = fetch_remote_info(&req.ip).await?;

    let new_peer = FleetNode {
        id: remote_info.device_id,
        name: req.name.unwrap_or(remote_info.hostname.clone()),
        hostname: remote_info.hostname,
        ip: req.ip.clone(),
        status: "online".to_string(),
        role: "secondary".to_string(),
        mode: "standalone".to_string(),
        forwarding_target: None,
        last_seen: chrono::Utc::now()
            .format("%Y-%m-%d %H:%M:%S UTC")
            .to_string(),
        overview: None,
        messages_per_minute: None,
        message_series: None,
    };

    // Save to config
    let mut config = state.config.read_config().await?;
    let mut peers: Vec<FleetNode> = config
        .apps
        .get("fleet_peers")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    // Remove existing entry for this IP
    peers.retain(|p| p.ip != req.ip);
    peers.push(new_peer.clone());

    let peers_value = serde_json::to_value(&peers)?;
    if let Some(obj) = config.apps.as_object_mut() {
        obj.insert("fleet_peers".to_string(), peers_value);
    } else {
        let mut obj = serde_json::Map::new();
        obj.insert("fleet_peers".to_string(), peers_value);
        config.apps = serde_json::Value::Object(obj);
    }

    state.config.write_config(&config).await?;

    Ok(Json(new_peer))
}

/// Unpair a node
pub async fn unpair_node(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut config = state.config.read_config().await?;
    let mut peers: Vec<FleetNode> = config
        .apps
        .get("fleet_peers")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    peers.retain(|p| p.id != id && p.ip != id);

    if let Some(obj) = config.apps.as_object_mut() {
        obj.insert("fleet_peers".to_string(), serde_json::to_value(&peers)?);
    }

    state.config.write_config(&config).await?;

    Ok(Json(serde_json::json!({"status": "unpaired", "id": id})))
}

/// Discovered node from mDNS scan
#[derive(Debug, Serialize)]
pub struct DiscoveredNode {
    pub hostname: String,
    pub ip: String,
    pub port: u16,
    pub already_paired: bool,
}

/// Scan local network for other Airwaves OS nodes via mDNS
pub async fn discover_nodes(
    State(state): State<AppState>,
) -> Result<Json<Vec<DiscoveredNode>>, AppError> {
    let config = state.config.read_config().await?;
    let existing_peers: Vec<FleetNode> = config
        .apps
        .get("fleet_peers")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let existing_ips: std::collections::HashSet<String> =
        existing_peers.iter().map(|p| p.ip.clone()).collect();

    let local_ip = get_primary_ip();
    let mut discovered = Vec::new();

    // Use avahi-browse to find _http._tcp services named "Airwaves OS"
    if let Ok(output) = std::process::Command::new("avahi-browse")
        .args(["-t", "-r", "-p", "_http._tcp"])
        .output()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let fields: Vec<&str> = line.split(';').collect();
            // avahi-browse -p format: +;iface;proto;name;type;domain
            // resolve format: =;iface;proto;name;type;domain;hostname;address;port;txt
            if fields.len() >= 9 && fields[0] == "=" {
                let name = fields[3];
                let ip = fields[7];
                let port: u16 = fields[8].parse().unwrap_or(80);

                // Only include Airwaves OS nodes
                if name.contains("Airwaves OS") && ip != local_ip {
                    discovered.push(DiscoveredNode {
                        hostname: fields[6].trim_end_matches('.').to_string(),
                        ip: ip.to_string(),
                        port,
                        already_paired: existing_ips.contains(ip),
                    });
                }
            }
        }
    }

    // Deduplicate by IP
    discovered.sort_by(|a, b| a.ip.cmp(&b.ip));
    discovered.dedup_by(|a, b| a.ip == b.ip);

    Ok(Json(discovered))
}

// ---- Helpers ----

fn get_primary_ip() -> String {
    if let Ok(output) = std::process::Command::new("ip")
        .args(["-4", "-j", "route", "get", "1.1.1.1"])
        .output()
    {
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
            if let Some(arr) = json.as_array() {
                if let Some(first) = arr.first() {
                    if let Some(src) = first["prefsrc"].as_str() {
                        return src.to_string();
                    }
                }
            }
        }
    }
    "unknown".to_string()
}

/// Fills a peer's live status, health and message rate.
async fn refresh_peer(mut peer: FleetNode) -> FleetNode {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
    {
        Ok(c) => c,
        Err(_) => return peer,
    };
    let base = format!("http://{}:8080/api/v1", peer.ip);
    let get_json = |path: &'static str| {
        let client = client.clone();
        let url = format!("{base}{path}");
        async move {
            let resp = client.get(&url).send().await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            resp.json::<serde_json::Value>().await.ok()
        }
    };
    let (overview, stats) = futures::join!(
        get_json("/system/overview"),
        get_json("/messages/stats?minutes=60&bucket=5"),
    );
    // Older managers may lack an endpoint; /health still says it's up.
    let reachable = overview.is_some() || stats.is_some() || probe_peer(&peer.ip).await;
    peer.status = if reachable { "online" } else { "offline" }.to_string();
    if reachable {
        peer.last_seen = chrono::Utc::now()
            .format("%Y-%m-%d %H:%M:%S UTC")
            .to_string();
    }
    peer.overview = overview;
    if let Some(stats) = stats {
        let (rate, series) = message_activity(stats);
        peer.messages_per_minute = rate;
        peer.message_series = series;
    }
    peer
}

/// Messages per minute and the per-bucket totals from a `/messages/stats` body.
fn message_activity(stats: serde_json::Value) -> (Option<f64>, Option<Vec<u64>>) {
    let rate = stats.pointer("/per_minute/total").and_then(|v| v.as_f64());
    let series = stats["series"].as_array().map(|points| {
        points
            .iter()
            .map(|p| p["total"].as_u64().unwrap_or(0))
            .collect()
    });
    (rate, series)
}

async fn probe_peer(ip: &str) -> bool {
    let url = format!("http://{}:8080/health", ip);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build();
    match client {
        Ok(c) => c
            .get(&url)
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false),
        Err(_) => false,
    }
}

struct RemoteInfo {
    hostname: String,
    device_id: String,
}

async fn fetch_remote_info(ip: &str) -> Result<RemoteInfo, AppError> {
    let url = format!("http://{}:8080/api/v1/system/info", ip);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let resp: serde_json::Value = client
        .get(&url)
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("Cannot reach remote: {}", e)))?
        .json()
        .await
        .map_err(|e| AppError::Internal(format!("Invalid response: {}", e)))?;

    let hostname = resp["hostname"].as_str().unwrap_or("unknown").to_string();
    let device_id = resp["device_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| hostname.clone());

    Ok(RemoteInfo {
        hostname,
        device_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_activity_reads_rate_and_series() {
        let stats = serde_json::json!({
            "per_minute": {"total": 12.5},
            "series": [{"t": "a", "total": 3}, {"t": "b", "total": 0}, {"t": "c", "total": 9}],
        });
        assert_eq!(message_activity(stats), (Some(12.5), Some(vec![3, 0, 9])));
        assert_eq!(message_activity(serde_json::json!({})), (None, None));
    }

    #[test]
    fn stored_peers_without_live_fields_still_load() {
        let peer: FleetNode = serde_json::from_value(serde_json::json!({
            "id": "x", "name": "Attic", "hostname": "attic", "ip": "10.0.0.2",
            "status": "online", "role": "secondary", "mode": "standalone",
            "last_seen": "2026-11-29 00:00:00 UTC",
        }))
        .unwrap();
        assert!(peer.overview.is_none());
        // Live fields are left out when absent, so saved peer lists stay small.
        assert!(serde_json::to_value(&peer)
            .unwrap()
            .get("overview")
            .is_none());
    }
}
