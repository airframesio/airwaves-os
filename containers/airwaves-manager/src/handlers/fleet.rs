use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::fleet_vpn;
use crate::ports::ConfigPort;
use crate::{AppError, AppState};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FleetNode {
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub link: Option<fleet_vpn::Link>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub poll_ms: Option<u64>,
    pub id: String,
    pub name: String,
    pub hostname: String,
    pub ip: String,
    pub status: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpn_id: Option<String>,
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
    pub managed_role: Option<String>,
    pub vpn: Option<fleet_vpn::Network>,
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
    let vpn = fleet_vpn::network().await;
    let local_node = FleetNode {
        link: None,
        poll_ms: None,
        id: config.device.id.clone(),
        name: config.device.name.clone(),
        hostname: sys_info.hostname.clone(),
        ip: get_primary_ip(),
        status: "online".to_string(),
        role: vpn.as_ref().map_or("primary", |n| n.role).to_string(),
        vpn_id: vpn.as_ref().map(|n| n.node_id.clone()),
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
    let live_peers =
        futures::future::join_all(peers.into_iter().map(|p| refresh_peer(p, vpn.as_ref()))).await;

    Ok(Json(FleetStatus {
        managed_role: crate::fleet_managed::role(),
        vpn,
        local_node,
        peers: live_peers,
    }))
}

#[derive(Deserialize)]
pub struct PairRequest {
    /// What the owner typed: an IP or hostname, with or without `http://`,
    /// a port or a trailing path.
    pub ip: String,
    pub name: Option<String>,
}

/// Pair with a remote Airwaves OS node
pub async fn pair_node(
    State(state): State<AppState>,
    Json(req): Json<PairRequest>,
) -> Result<Json<FleetNode>, AppError> {
    let vpn = fleet_vpn::network().await;
    let (remote_info, vpn_id) = if let Some(n) = vpn {
        let target = n.target(req.ip.trim()).ok_or_else(|| {
            AppError::BadRequest("Choose a visible VPN node from a connected primary.".into())
        })?;
        let client =
            fleet_vpn::client().map_err(|_| AppError::BadRequest("VPN unavailable".into()))?;
        let base = format!("http://{}:9443", target.ip);
        let info = fetch_info(&client, &base).await.map_err(|_| {
            AppError::BadRequest(
                "No VPN response. Check the secondary’s primary ID and network access rules."
                    .into(),
            )
        })?;
        (info, Some(target.id.clone()))
    } else {
        let addr = PeerAddr::parse(&req.ip).map_err(AppError::BadRequest)?;
        (find_peer(&addr).await.map_err(AppError::BadRequest)?, None)
    };

    let mut config = state.config.edit_config().await?;
    if !config.device.id.is_empty() && remote_info.device_id == config.device.id {
        return Err(AppError::BadRequest(format!(
            "{} is this device. Enter the address of the other Airwaves OS device.",
            remote_info.address
        )));
    }

    let new_peer = FleetNode {
        link: None,
        poll_ms: None,
        id: remote_info.device_id,
        name: req
            .name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(remote_info.hostname.clone()),
        hostname: remote_info.hostname,
        ip: remote_info.address.clone(),
        status: "online".to_string(),
        role: "secondary".to_string(),
        vpn_id,
        mode: "standalone".to_string(),
        forwarding_target: None,
        last_seen: chrono::Utc::now()
            .format("%Y-%m-%d %H:%M:%S UTC")
            .to_string(),
        overview: None,
        messages_per_minute: None,
        message_series: None,
    };

    let mut peers: Vec<FleetNode> = config
        .apps
        .get("fleet_peers")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    // Replace an earlier entry for the same device or address.
    if peers.iter().any(|p| {
        p.vpn_id.is_some()
            && p.vpn_id != new_peer.vpn_id
            && (p.id == new_peer.id || p.ip == new_peer.ip)
    }) {
        return Err(AppError::BadRequest(
            "Unpair the previous VPN identity before replacing it.".into(),
        ));
    }
    peers.retain(|p| {
        p.ip != new_peer.ip
            && p.id != new_peer.id
            && (p.vpn_id.is_none() || p.vpn_id != new_peer.vpn_id)
    });
    peers.push(new_peer.clone());

    let peers_value = serde_json::to_value(&peers)?;
    if let Some(obj) = config.apps.as_object_mut() {
        obj.insert("fleet_peers".to_string(), peers_value);
    } else {
        let mut obj = serde_json::Map::new();
        obj.insert("fleet_peers".to_string(), peers_value);
        config.apps = serde_json::Value::Object(obj);
    }

    config.save().await?;

    Ok(Json(new_peer))
}

/// Unpair a node
pub async fn unpair_node(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut config = state.config.edit_config().await?;
    let mut peers: Vec<FleetNode> = config
        .apps
        .get("fleet_peers")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    let pinned = peers
        .iter()
        .find(|p| p.id == id || p.ip == id)
        .and_then(|p| p.vpn_id.clone());
    peers.retain(|p| p.id != id && p.ip != id);

    if let Some(obj) = config.apps.as_object_mut() {
        obj.insert("fleet_peers".to_string(), serde_json::to_value(&peers)?);
    }

    config.save().await?;

    let mut disconnected = None;
    if let Some(pin) = pinned {
        disconnected = Some(false);
        if let (Some(n), Ok(client)) = (fleet_vpn::network().await, fleet_vpn::client()) {
            if let Some(peer) = n.target(&pin) {
                disconnected = Some(
                    client
                        .post(format!("http://{}:9443/disconnect", peer.ip))
                        .send()
                        .await
                        .is_ok_and(|r| r.status().is_success()),
                );
            }
        }
    }
    Ok(Json(
        serde_json::json!({"status": "unpaired", "id": id, "secondary_paused":disconnected}),
    ))
}

/// A device found by a network scan.
#[derive(Debug, Serialize)]
pub struct DiscoveredNode {
    pub hostname: String,
    pub ip: String,
    pub port: u16,
    /// What to pair with: the IP, plus the port when it isn't 80.
    pub address: String,
    pub already_paired: bool,
}

/// Finds other Airwaves OS devices on the local network: mDNS through the
/// host's avahi (which advertises "Airwaves OS on <host>"), plus every
/// address of this device's /24 that answers like an Airwaves OS device, for
/// networks that drop multicast.
pub async fn discover_nodes(
    State(state): State<AppState>,
) -> Result<Json<Vec<DiscoveredNode>>, AppError> {
    let config = state.config.read_config().await?;
    let existing_peers: Vec<FleetNode> = config
        .apps
        .get("fleet_peers")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    if let Some(n) = fleet_vpn::network().await {
        return Ok(Json(
            n.peers
                .iter()
                .filter(|p| n.target(&p.id).is_some())
                .map(|p| DiscoveredNode {
                    hostname: p.hostname.clone(),
                    ip: p.ip.to_string(),
                    port: 9443,
                    address: p.id.clone(),
                    already_paired: existing_peers
                        .iter()
                        .any(|peer| peer.vpn_id.as_ref() == Some(&p.id)),
                })
                .collect(),
        ));
    }
    let paired: std::collections::HashSet<String> = existing_peers
        .iter()
        .filter_map(|p| PeerAddr::parse(&p.ip).ok())
        .map(|a| a.authority())
        .chain(existing_peers.iter().map(|p| p.id.clone()))
        .collect();

    let own_hostname = {
        use crate::ports::SystemPort;
        state
            .system
            .get_info()
            .map(|i| i.hostname)
            .unwrap_or_default()
    };
    let local_ip = get_primary_ip();
    let (mdns, swept) = futures::join!(mdns_browse(), sweep_subnet(&local_ip));
    let own = OwnDevice {
        ips: host_ipv4_addrs(),
        primary_ip: local_ip,
        hostname: own_hostname,
        id: config.device.id.clone(),
    };

    Ok(Json(merge_discovered(mdns, swept, &own, &paired)))
}

/// What identifies this device on the network, so a scan leaves it out.
struct OwnDevice {
    /// Every IPv4 address of the host: LAN, loopback and Docker bridges.
    ips: Vec<String>,
    /// The LAN address (route to the internet).
    primary_ip: String,
    hostname: String,
    id: String,
}

/// `airwaves-1a2b3c.local.` and `Airwaves-1A2B3C` are the same host.
fn host_key(hostname: &str) -> String {
    let h = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
    h.strip_suffix(".local").map(str::to_string).unwrap_or(h)
}

/// Same /24 as the LAN address: the address other devices can reach.
fn same_subnet(ip: &str, primary: &str) -> bool {
    match (
        ip.parse::<std::net::Ipv4Addr>(),
        primary.parse::<std::net::Ipv4Addr>(),
    ) {
        (Ok(a), Ok(b)) => a.octets()[..3] == b.octets()[..3],
        _ => false,
    }
}

/// Joins mDNS answers (hostname, IP, port) and swept devices (hostname, IP,
/// device id): this device left out (any of its addresses, its hostname or
/// its id; avahi announces it on loopback and every Docker bridge too), one
/// entry per device (the address on our LAN when it has several), sorted by
/// address.
fn merge_discovered(
    mdns: Vec<(String, String, u16)>,
    swept: Vec<(String, String, String)>,
    own: &OwnDevice,
    paired: &std::collections::HashSet<String>,
) -> Vec<DiscoveredNode> {
    let own_host = host_key(&own.hostname);
    let mut out: Vec<(String, String, DiscoveredNode)> = Vec::new();
    let mut push = |hostname: String, ip: String, port: u16, device_id: &str| {
        let Ok(addr) = ip.parse::<std::net::Ipv4Addr>() else {
            return;
        };
        if addr.is_loopback()
            || addr.is_link_local()
            || addr.is_unspecified()
            || ip == own.primary_ip
            || own.ips.contains(&ip)
            || (!own.id.is_empty() && device_id == own.id)
            // The hostname only identifies this device when the answer
            // carries no id: another box may be given the same name.
            || (device_id.is_empty() && !own_host.is_empty() && host_key(&hostname) == own_host)
        {
            return;
        }
        let address = PeerAddr {
            host: ip.clone(),
            port: Some(port),
        }
        .authority();
        let node = DiscoveredNode {
            already_paired: paired.contains(&address)
                || (!device_id.is_empty() && paired.contains(device_id)),
            hostname: hostname.clone(),
            ip: ip.clone(),
            port,
            address,
        };
        let hk = host_key(&hostname);
        let id = device_id.to_string();
        // Same device: same address, same id, or same hostname unless the
        // ids say they are two devices.
        if let Some(existing) = out.iter_mut().find(|(eid, h, d)| {
            d.ip == ip
                || (!id.is_empty() && *eid == id)
                || (!hk.is_empty() && *h == hk && (id.is_empty() || eid.is_empty() || *eid == id))
        }) {
            if existing.0.is_empty() {
                existing.0 = id;
            }
            // Same device again: keep the address on our LAN.
            if existing.2.ip != ip
                && same_subnet(&ip, &own.primary_ip)
                && !same_subnet(&existing.2.ip, &own.primary_ip)
            {
                let paired_before = existing.2.already_paired;
                let name = existing.2.hostname.clone();
                existing.2 = node;
                existing.2.hostname = name;
                existing.2.already_paired |= paired_before;
            } else {
                existing.2.already_paired |= node.already_paired;
            }
            return;
        }
        out.push((id, hk, node));
    };
    // mDNS first: it gives the .local name people recognise.
    for (hostname, ip, port) in mdns {
        let id = swept
            .iter()
            .find(|(_, sip, _)| *sip == ip)
            .map(|(_, _, id)| id.as_str())
            .unwrap_or("");
        push(hostname, ip, port, id);
    }
    for (hostname, ip, id) in &swept {
        push(hostname.clone(), ip.clone(), 80, id);
    }
    let mut out: Vec<DiscoveredNode> = out.into_iter().map(|(_, _, d)| d).collect();
    out.sort_by_key(|d| {
        d.ip.parse::<std::net::Ipv4Addr>()
            .map(u32::from)
            .unwrap_or(u32::MAX)
    });
    out
}

/// `avahi-browse` run on the host: the container has avahi-utils but no
/// D-Bus link to the host's avahi-daemon, so a plain run finds nothing.
/// Returns (hostname, IPv4, port) for each "Airwaves OS" service.
async fn mdns_browse() -> Vec<(String, String, u16)> {
    let via_nsenter = std::env::var("HOST_VIA_NSENTER")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let output = tokio::task::spawn_blocking(move || {
        let browse = [
            "timeout",
            "5",
            "avahi-browse",
            "-t",
            "-r",
            "-p",
            "-k",
            "-l",
            "_http._tcp",
        ];
        let mut cmd = if via_nsenter {
            let mut c = std::process::Command::new("nsenter");
            c.args(["-t", "1", "-m", "-u", "-i", "-n", "-p", "--"])
                .args(browse);
            c
        } else {
            let mut c = std::process::Command::new(browse[0]);
            c.args(&browse[1..]);
            c
        };
        cmd.output().ok()
    })
    .await
    .ok()
    .flatten();
    match output {
        Some(o) => parse_avahi_browse(&String::from_utf8_lossy(&o.stdout)),
        None => Vec::new(),
    }
}

/// Reads `avahi-browse -p -r` output. Resolved lines are
/// `=;iface;proto;name;type;domain;hostname;address;port;txt`, and names are
/// escaped: `Airwaves\032OS\032on\032airwaves-1a2b3c`.
fn parse_avahi_browse(stdout: &str) -> Vec<(String, String, u16)> {
    let mut found: Vec<(String, String, u16)> = Vec::new();
    for line in stdout.lines() {
        let fields: Vec<&str> = line.split(';').collect();
        if fields.len() < 9 || fields[0] != "=" || fields[2] != "IPv4" {
            continue;
        }
        let name = unescape_avahi(fields[3]);
        let txt = fields.get(9).copied().unwrap_or("");
        if !name.contains("Airwaves OS") && !txt.contains("product=Airwaves OS") {
            continue;
        }
        let ip = fields[7].to_string();
        if ip.parse::<std::net::Ipv4Addr>().is_err() {
            continue;
        }
        let port = fields[8].parse().unwrap_or(80);
        let hostname = unescape_avahi(fields[6]).trim_end_matches('.').to_string();
        if !found.iter().any(|(_, i, _)| *i == ip) {
            found.push((hostname, ip, port));
        }
    }
    found
}

/// Undoes avahi's label escaping: `\032` is a byte in decimal, `\.` a dot.
fn unescape_avahi(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(u8::is_ascii_digit) {
            let n: u32 = s[i + 1..i + 4].parse().unwrap_or(0);
            out.push(n.min(255) as u8);
            i += 4;
        } else if b[i] == b'\\' && i + 1 < b.len() {
            out.push(b[i + 1]);
            i += 2;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Asks every address of this device's /24 (private ranges only) for
/// `/api/v1/system/info` on port 80. Returns (hostname, IP, device id).
async fn sweep_subnet(local_ip: &str) -> Vec<(String, String, String)> {
    use futures::stream::StreamExt;
    let Ok(local) = local_ip.parse::<std::net::Ipv4Addr>() else {
        return Vec::new();
    };
    if !local.is_private() {
        return Vec::new();
    }
    let Ok(client) = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_millis(800))
        .timeout(std::time::Duration::from_millis(2000))
        .no_proxy()
        .build()
    else {
        return Vec::new();
    };
    let [a, b, c, me] = local.octets();
    futures::stream::iter((1u8..=254).filter(move |d| *d != me))
        .map(|d| {
            let client = client.clone();
            async move {
                let ip = format!("{a}.{b}.{c}.{d}");
                let info = fetch_info(&client, &format!("http://{ip}")).await.ok()?;
                Some((info.hostname, ip, info.device_id))
            }
        })
        .buffer_unordered(64)
        .filter_map(|x| async move { x })
        .collect()
        .await
}

// ---- Helpers ----

/// Runs `ip` in the host's network namespace when the manager can (it sits
/// on Docker bridges, so its own view gives a 172.x address).
fn host_ip_json(args: &[&str]) -> Option<serde_json::Value> {
    let via_nsenter = std::env::var("HOST_VIA_NSENTER")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let mut cmd = if via_nsenter {
        let mut c = std::process::Command::new("nsenter");
        c.args(["-t", "1", "-n", "--", "ip"]);
        c
    } else {
        std::process::Command::new("ip")
    };
    let output = cmd.args(args).output().ok()?;
    serde_json::from_slice(&output.stdout).ok()
}

/// The host's LAN address (the source of its route to the internet).
fn get_primary_ip() -> String {
    host_ip_json(&["-4", "-j", "route", "get", "1.1.1.1"])
        .and_then(|j| j.get(0)?.get("prefsrc")?.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string())
}

/// Every IPv4 address on the host's interfaces.
fn host_ipv4_addrs() -> Vec<String> {
    parse_ip_addr_json(&host_ip_json(&["-4", "-j", "addr"]).unwrap_or_default())
}

fn parse_ip_addr_json(json: &serde_json::Value) -> Vec<String> {
    json.as_array()
        .into_iter()
        .flatten()
        .filter_map(|iface| iface.get("addr_info")?.as_array())
        .flatten()
        .filter_map(|a| a.get("local")?.as_str().map(str::to_string))
        .collect()
}

/// Fills a peer's live status, health and message rate.
async fn refresh_peer(mut peer: FleetNode, vpn: Option<&fleet_vpn::Network>) -> FleetNode {
    peer.status = "offline".into();
    peer.overview = None;
    peer.messages_per_minute = None;
    peer.message_series = None;
    let client = match (vpn, peer.vpn_id.as_deref()) {
        (Some(n), Some(id)) => {
            let Some(target) = n.target(id) else {
                return peer;
            };
            peer.link = Some(target.link.clone());
            peer.ip = format!("{}:9443", target.ip);
            let Ok(client) = fleet_vpn::client() else {
                return peer;
            };
            client
        }
        (None, None) => match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()
        {
            Ok(c) => c,
            Err(_) => return peer,
        },
        _ => return peer,
    };
    let base = format!("{}/api/v1", peer_base_url(&peer.ip));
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
    let started = std::time::Instant::now();
    let (overview, stats) = futures::join!(
        get_json("/system/overview"),
        get_json("/messages/stats?minutes=60&bucket=5"),
    );
    // Older managers may lack an endpoint; /health still says it's up.
    let reachable =
        overview.is_some() || stats.is_some() || (vpn.is_none() && probe_peer(&peer.ip).await);
    peer.status = if reachable { "online" } else { "offline" }.to_string();
    if reachable {
        peer.poll_ms = Some(started.elapsed().as_millis() as u64);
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

/// Base URL of a stored peer. Peers are reached through their gateway on
/// port 80 (the manager's own port 8080 isn't published on the network); a
/// stored `host:port` keeps its port.
fn peer_base_url(stored: &str) -> String {
    match PeerAddr::parse(stored) {
        Ok(a) => format!("http://{}", a.authority()),
        Err(_) => format!("http://{stored}"),
    }
}

async fn probe_peer(stored: &str) -> bool {
    let url = format!("{}/health", peer_base_url(stored));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .no_proxy()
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

/// A peer address as the owner typed it, reduced to host and optional port:
/// `192.168.1.20`, `http://192.168.1.20/`, `airwaves-1a2b3c.local:8080`,
/// `[fe80::1]`.
#[derive(Debug, Clone, PartialEq)]
struct PeerAddr {
    host: String,
    port: Option<u16>,
}

impl PeerAddr {
    fn parse(input: &str) -> Result<Self, String> {
        let typed = input.trim();
        let bad = || {
            format!(
                "\"{typed}\" isn't an IP address or hostname. Enter something like 192.168.1.20 or airwaves-1a2b3c.local."
            )
        };
        if typed.is_empty() {
            return Err("Enter the IP address or hostname of the other device.".to_string());
        }
        let mut s = typed;
        if let Some((scheme, rest)) = s.split_once("://") {
            if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
                return Err(bad());
            }
            s = rest;
        }
        // Drop any path, query or fragment, then credentials.
        let s = s.split(['/', '?', '#']).next().unwrap_or("");
        let s = s.rsplit_once('@').map(|(_, h)| h).unwrap_or(s);

        let (host, port) = if let Some(rest) = s.strip_prefix('[') {
            let (h, after) = rest.split_once(']').ok_or_else(bad)?;
            let port = match after.strip_prefix(':') {
                Some(p) => Some(p),
                None if after.is_empty() => None,
                None => return Err(bad()),
            };
            (h.to_string(), port)
        } else if s.matches(':').count() == 1 {
            let (h, p) = s.split_once(':').unwrap_or((s, ""));
            (h.to_string(), Some(p))
        } else {
            (s.to_string(), None)
        };
        let port = match port {
            None | Some("") => None,
            Some(p) => match p.parse::<u16>() {
                Ok(n) if n > 0 => Some(n),
                _ => return Err(format!("\"{p}\" isn't a valid port number.")),
            },
        };

        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let valid = if host.contains(':') {
            host.parse::<std::net::Ipv6Addr>().is_ok()
        } else {
            !host.is_empty()
                && host.len() <= 253
                && host.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                })
        };
        if !valid {
            return Err(bad());
        }
        Ok(PeerAddr {
            host,
            port: port.filter(|p| *p != 80),
        })
    }

    /// `host`, `host:port`, or `[v6]:port`; port 80 is left out.
    fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        match self.port {
            Some(p) if p != 80 => format!("{host}:{p}"),
            _ => host,
        }
    }
}

struct RemoteInfo {
    hostname: String,
    device_id: String,
    /// The address that answered, as stored with the peer.
    address: String,
}

enum InfoError {
    Unreachable(&'static str),
    NotAirwaves,
}

/// Reads `/api/v1/system/info` and checks it came from an Airwaves OS manager.
async fn fetch_info(client: &reqwest::Client, base: &str) -> Result<RemoteInfo, InfoError> {
    let resp = client
        .get(format!("{base}/api/v1/system/info"))
        .send()
        .await
        .map_err(|e| {
            InfoError::Unreachable(if e.is_timeout() {
                "it didn't answer in time"
            } else {
                "nothing answered at that address"
            })
        })?;
    if !resp.status().is_success() {
        return Err(InfoError::NotAirwaves);
    }
    let body: serde_json::Value = resp.json().await.map_err(|_| InfoError::NotAirwaves)?;
    remote_info_from(base, &body).ok_or(InfoError::NotAirwaves)
}

fn remote_info_from(base: &str, body: &serde_json::Value) -> Option<RemoteInfo> {
    body.get("airwaves_version")?;
    let hostname = body.get("hostname")?.as_str()?.to_string();
    let device_id = body["device_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| hostname.clone());
    Some(RemoteInfo {
        hostname,
        device_id,
        address: base.trim_start_matches("http://").to_string(),
    })
}

/// Finds the Airwaves OS device at an address: on the port given, else the
/// gateway on 80, then 8080 (a manager run on its own). Errors are written
/// for the owner.
async fn find_peer(addr: &PeerAddr) -> Result<RemoteInfo, String> {
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(4))
        .timeout(std::time::Duration::from_secs(6))
        .no_proxy()
        .build()
        .map_err(|e| format!("Couldn't start the request: {e}"))?;
    let ports: Vec<Option<u16>> = match addr.port {
        Some(p) => vec![Some(p)],
        None => vec![None, Some(8080)],
    };
    let mut answered = false;
    let mut reason = "";
    for port in ports {
        let a = PeerAddr {
            host: addr.host.clone(),
            port,
        };
        match fetch_info(&client, &format!("http://{}", a.authority())).await {
            Ok(info) => return Ok(info),
            Err(InfoError::NotAirwaves) => answered = true,
            Err(InfoError::Unreachable(r)) => {
                if reason.is_empty() {
                    reason = r;
                }
            }
        }
    }
    let shown = addr.authority();
    if answered {
        Err(format!(
            "{shown} answered, but it isn't an Airwaves OS device, or its Airwaves OS is too old to pair. Update it and try again."
        ))
    } else {
        Err(format!(
            "Couldn't reach {shown} from this device ({reason}). Check that it's switched on and on the same network, and that http://{shown}/ opens in a browser."
        ))
    }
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

    #[tokio::test]
    async fn pinned_peer_never_downgrades_when_vpn_is_removed() {
        let peer: FleetNode = serde_json::from_value(serde_json::json!({
            "id":"id","hostname":"remote","name":"Remote","ip":"127.0.0.1",
            "status":"online","role":"secondary","mode":"standalone",
            "last_seen":"before","vpn_id":"pinned","messages_per_minute":12
        }))
        .unwrap();
        let offline = refresh_peer(peer, None).await;
        assert_eq!(offline.status, "offline");
        assert!(offline.messages_per_minute.is_none());
        assert_eq!(offline.last_seen, "before");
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

    fn addr(s: &str) -> PeerAddr {
        PeerAddr::parse(s).unwrap()
    }

    #[test]
    fn peer_address_accepts_every_way_people_type_it() {
        for typed in [
            "192.168.88.249",
            " 192.168.88.249 ",
            "http://192.168.88.249/",
            "HTTP://192.168.88.249",
            "https://192.168.88.249/fleet?x=1",
            "192.168.88.249:80",
            "http://192.168.88.249:80/",
        ] {
            assert_eq!(addr(typed).authority(), "192.168.88.249", "{typed}");
        }
        assert_eq!(
            addr("Airwaves-1A2B3C.local.").authority(),
            "airwaves-1a2b3c.local"
        );
        assert_eq!(addr("http://10.0.0.5:8080/").authority(), "10.0.0.5:8080");
        assert_eq!(addr("[fe80::1]").authority(), "[fe80::1]");
        assert_eq!(
            addr("http://[fe80::1]:8080/x").authority(),
            "[fe80::1]:8080"
        );
        assert_eq!(addr("fe80::1").authority(), "[fe80::1]");
    }

    #[test]
    fn peer_address_rejects_junk_with_a_readable_message() {
        for typed in [
            "",
            "   ",
            "ftp://10.0.0.1",
            "10.0.0.1:99999",
            "my device",
            "-bad.local",
            "a..b",
        ] {
            let err = PeerAddr::parse(typed).unwrap_err();
            assert!(!err.contains("Error"), "{typed}: {err}");
        }
        assert!(PeerAddr::parse("10.0.0.1:0").unwrap_err().contains("port"));
    }

    #[test]
    fn stored_peers_are_reached_through_the_gateway() {
        assert_eq!(peer_base_url("10.0.0.2"), "http://10.0.0.2");
        assert_eq!(peer_base_url("10.0.0.2:8080"), "http://10.0.0.2:8080");
    }

    #[test]
    fn avahi_names_are_unescaped_and_ipv6_skipped() {
        let out = "+;eth0;IPv4;Airwaves\\032OS\\032on\\032airwaves-1a2b3c;Web Site;local\n\
=;eth0;IPv6;Airwaves\\032OS\\032on\\032airwaves-1a2b3c;_http._tcp;local;airwaves-1a2b3c.local;fe80::1;80;\"product=Airwaves OS\"\n\
=;eth0;IPv4;Airwaves\\032OS\\032on\\032airwaves-1a2b3c;_http._tcp;local;airwaves-1a2b3c.local;192.168.88.249;80;\"path=/\" \"product=Airwaves OS\"\n\
=;eth0;IPv4;Airwaves\\032OS\\032on\\032airwaves-1a2b3c;_http._tcp;local;airwaves-1a2b3c.local;192.168.88.249;80;\n\
=;eth0;IPv4;Printer;_http._tcp;local;printer.local;192.168.88.10;80;\n";
        assert_eq!(
            parse_avahi_browse(out),
            vec![(
                "airwaves-1a2b3c.local".to_string(),
                "192.168.88.249".to_string(),
                80
            )]
        );
        assert_eq!(unescape_avahi("a\\.b\\\\c\\032d"), "a.b\\c d");
    }

    fn own() -> OwnDevice {
        OwnDevice {
            ips: ["127.0.0.1", "172.17.0.1", "172.18.0.1", "192.168.88.250"]
                .map(String::from)
                .to_vec(),
            primary_ip: "192.168.88.250".into(),
            hostname: "airwaves-n100-1".into(),
            id: "own".into(),
        }
    }

    #[test]
    fn discovered_list_skips_this_device_and_marks_paired() {
        let paired: std::collections::HashSet<String> =
            ["192.168.88.12".to_string()].into_iter().collect();
        let list = merge_discovered(
            vec![("airwaves-aa.local".into(), "192.168.88.249".into(), 80)],
            vec![
                (
                    "airwaves-aa".into(),
                    "192.168.88.249".into(),
                    "id-aa".into(),
                ),
                ("airwaves-bb".into(), "192.168.88.12".into(), "id-bb".into()),
                ("me".into(), "192.168.88.250".into(), "own".into()),
                ("me-again".into(), "192.168.88.3".into(), "own".into()),
            ],
            &own(),
            &paired,
        );
        let ips: Vec<_> = list
            .iter()
            .map(|d| (d.hostname.as_str(), d.ip.as_str(), d.already_paired))
            .collect();
        assert_eq!(
            ips,
            vec![
                ("airwaves-bb", "192.168.88.12", true),
                ("airwaves-aa.local", "192.168.88.249", false)
            ]
        );
    }

    #[test]
    fn own_loopback_docker_and_lan_announcements_are_left_out() {
        // What BenCos18's N100 showed on 1.0.63: avahi answers for itself on
        // lo, every Docker bridge and the LAN.
        let mut mdns: Vec<(String, String, u16)> = [
            "127.0.0.1",
            "172.17.0.1",
            "172.18.0.1",
            "172.20.0.1",
            "172.21.0.1",
            "192.168.88.250",
        ]
        .iter()
        .map(|ip| ("airwaves-n100-1.local".to_string(), ip.to_string(), 80))
        .collect();
        mdns.push(("airwaves-8fe01d.local".into(), "192.168.88.249".into(), 80));
        let list = merge_discovered(mdns, vec![], &own(), &Default::default());
        let ips: Vec<_> = list
            .iter()
            .map(|d| (d.hostname.as_str(), d.ip.as_str()))
            .collect();
        assert_eq!(ips, vec![("airwaves-8fe01d.local", "192.168.88.249")]);
    }

    #[test]
    fn a_device_with_several_addresses_is_listed_once_on_our_lan() {
        let list = merge_discovered(
            vec![
                ("airwaves-cc.local".into(), "10.5.0.7".into(), 80),
                ("airwaves-cc.local".into(), "192.168.88.40".into(), 80),
                ("Airwaves-CC.local.".into(), "172.30.0.1".into(), 80),
            ],
            vec![],
            &own(),
            &Default::default(),
        );
        let ips: Vec<_> = list.iter().map(|d| d.ip.as_str()).collect();
        assert_eq!(ips, vec!["192.168.88.40"]);
    }

    #[test]
    fn same_name_with_another_id_is_another_device() {
        let list = merge_discovered(
            vec![],
            vec![
                (
                    "airwaves-n100-1".into(),
                    "192.168.88.60".into(),
                    "other".into(),
                ),
                ("receiver".into(), "192.168.88.40".into(), "id-a".into()),
                ("receiver".into(), "192.168.88.41".into(), "id-b".into()),
            ],
            &own(),
            &["192.168.88.41".to_string()].into_iter().collect(),
        );
        let got: Vec<_> = list
            .iter()
            .map(|d| (d.ip.as_str(), d.already_paired))
            .collect();
        assert_eq!(
            got,
            vec![
                ("192.168.88.40", false),
                ("192.168.88.41", true),
                ("192.168.88.60", false)
            ]
        );
    }

    #[test]
    fn host_addresses_come_from_ip_addr_json() {
        let json = serde_json::json!([
            {"ifname": "lo", "addr_info": [{"local": "127.0.0.1"}]},
            {"ifname": "enp1s0", "addr_info": [{"local": "192.168.88.250"}]},
            {"ifname": "docker0", "addr_info": [{"local": "172.17.0.1"}]}
        ]);
        assert_eq!(
            parse_ip_addr_json(&json),
            vec!["127.0.0.1", "192.168.88.250", "172.17.0.1"]
        );
    }

    #[test]
    fn only_airwaves_managers_count() {
        let ok = serde_json::json!({"hostname": "airwaves-1a2b3c", "device_id": "d1", "airwaves_version": "1.0.62"});
        let info = remote_info_from("http://192.168.88.249", &ok).unwrap();
        assert_eq!(
            (info.device_id.as_str(), info.address.as_str()),
            ("d1", "192.168.88.249")
        );
        assert!(remote_info_from("http://x", &serde_json::json!({"hostname": "router"})).is_none());
    }
}
