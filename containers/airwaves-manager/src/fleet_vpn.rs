//! Device-local trust policy. A missing/offline VPN never authorizes a LAN retry.
use crate::{
    handlers::{forwarding, system},
    AppState,
};
use serde::Serialize;
use serde_json::Value;
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream},
    time::timeout,
};

#[derive(Debug, Serialize)]
pub struct Network {
    pub role: &'static str,
    pub node_id: String,
    pub primary: String,
    pub ready: bool,
    pub backend: String,
    pub online: Option<bool>,
    pub queued: usize,
    pub dropped_since_poll: u64,
    pub paused: bool,
    #[serde(skip)]
    pub peers: Vec<Peer>,
}
#[derive(Debug)]
pub struct Peer {
    pub id: String,
    pub hostname: String,
    pub ip: Ipv4Addr,
    pub link: Link,
}

#[derive(Debug, Serialize, Clone)]
pub struct Link {
    pub direct: bool,
    pub relay_region: String,
    pub rx_bytes: Option<u64>,
    pub tx_bytes: Option<u64>,
    pub online: Option<bool>,
}

pub fn policy() -> Option<String> {
    let dir = crate::backup::config_dir().join("fleet-vpn");
    if matches!(dir.try_exists(), Ok(false)) {
        return None;
    }
    Some(
        std::fs::read_to_string(dir.join("primary"))
            .unwrap_or_default()
            .trim()
            .to_owned(),
    )
}

fn pause_file() -> std::path::PathBuf {
    crate::backup::config_dir().join("fleet-vpn/paused")
}
pub fn paused() -> bool {
    pause_file().try_exists().unwrap_or(true)
}

// The owner's existing Airframes relay can restrict a linked device, even if
// only the primary is linked. Increasing access always requires local action.
pub async fn pause() -> Result<axum::Json<Value>, crate::AppError> {
    if policy().is_none() {
        return Err(crate::AppError::BadRequest(
            "Fleet VPN is not configured".into(),
        ));
    }
    std::fs::write(pause_file(), b"paused\n")?;
    crate::fleet_feed::stop();
    Ok(axum::Json(serde_json::json!({"paused":true})))
}
pub async fn resume() -> Result<axum::Json<Value>, crate::AppError> {
    if paused() {
        std::fs::remove_file(pause_file())?;
    }
    Ok(axum::Json(serde_json::json!({"paused":false})))
}

async fn status() -> Value {
    let mut cmd = tokio::process::Command::new("tailscale");
    cmd.args(["status", "--json"]).kill_on_drop(true);
    if let Ok(Ok(out)) = timeout(Duration::from_secs(2), cmd.output()).await {
        if out.status.success() {
            return serde_json::from_slice(&out.stdout).unwrap_or_default();
        }
    }
    Value::Null
}

pub async fn network() -> Option<Network> {
    let primary = policy()?;
    let mut n = parse(primary, &status().await);
    n.paused = paused();
    n.ready &= !n.paused;
    Some(n)
}

fn parse(primary: String, s: &Value) -> Network {
    let node_id = s["Self"]["ID"].as_str().unwrap_or_default().to_owned();
    let role = match primary.as_str() {
        "self" => "primary",
        "" => "unconfigured",
        _ => "secondary",
    };
    let peers: Vec<_> = s["Peer"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .filter_map(|p| {
            let id = p["ID"].as_str()?;
            if id.is_empty() || id == node_id || p["Expired"] == true {
                return None;
            }
            let ip = p["TailscaleIPs"]
                .as_array()?
                .iter()
                .filter_map(|v| v.as_str()?.parse::<Ipv4Addr>().ok())
                .find(|ip| matches!(ip.octets(), [100, 64..=127, _, _]))?;
            Some(Peer {
                id: id.to_owned(),
                hostname: p["HostName"].as_str().unwrap_or_default().to_owned(),
                ip,
                link: Link {
                    direct: p["CurAddr"].as_str().is_some_and(|v| !v.is_empty()),
                    relay_region: p["Relay"].as_str().unwrap_or_default().to_owned(),
                    rx_bytes: p["RxBytes"].as_u64(),
                    tx_bytes: p["TxBytes"].as_u64(),
                    online: p["Online"].as_bool(),
                },
            })
        })
        .collect();
    let ready = s["BackendState"] == "Running"
        && !node_id.is_empty()
        && (role == "primary" || peers.iter().any(|p| p.id == primary));
    let (queued, dropped_since_poll) = crate::fleet_feed::backlog();
    Network {
        backend: s["BackendState"].as_str().unwrap_or("Unavailable").into(),
        online: s["Self"]["Online"].as_bool(),
        queued,
        dropped_since_poll,
        role,
        node_id,
        primary,
        ready,
        paused: false,
        peers,
    }
}

impl Network {
    pub fn target(&self, id: &str) -> Option<&Peer> {
        self.peers
            .iter()
            .find(|p| self.ready && self.role == "primary" && p.id == id)
    }
    fn allows(&self, ip: Ipv4Addr) -> bool {
        self.ready
            && self.role == "secondary"
            && self
                .peers
                .iter()
                .any(|p| p.id == self.primary && p.ip == ip)
    }
}

pub fn client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .proxy(reqwest::Proxy::http("http://127.0.0.1:10555")?)
        .build()
}

// Only the dedicated Serve TCP forwarder on loopback supplies this header.
// Never use an HTTP header supplied by a remote caller for authorization.
async fn source(stream: &mut TcpStream) -> Option<Ipv4Addr> {
    let mut buf = [0; 108];
    for i in 0..buf.len() {
        buf[i] = stream.read_u8().await.ok()?;
        if buf[i] == b'\n' {
            let line = std::str::from_utf8(&buf[..=i])
                .ok()?
                .strip_prefix("PROXY TCP4 ")?;
            return line.split_once(' ')?.0.parse().ok();
        }
    }
    None
}

struct Restricted(TcpListener);
impl axum::serve::Listener for Restricted {
    type Io = TcpStream;
    type Addr = SocketAddr;
    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (mut stream, addr) = axum::serve::Listener::accept(&mut self.0).await;
            if let Ok(Some(ip)) = timeout(Duration::from_secs(2), source(&mut stream)).await {
                if network().await.is_some_and(|n| n.allows(ip)) {
                    return (stream, addr);
                }
            }
        }
    }
}

pub fn serve(state: AppState) {
    if policy().is_none() && crate::fleet_managed::role().is_some() {
        tokio::spawn(async move {
            while policy().is_none() {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            start(state);
        });
    } else {
        start(state);
    }
}

fn start(state: AppState) {
    if policy().as_deref() == Some("self") {
        tokio::spawn(crate::fleet_feed::run(state));
        return;
    }
    if !matches!(policy(),Some(p) if !p.is_empty() && p!="self") {
        return;
    }
    tokio::spawn(async move {
        let app = axum::Router::new()
            .route("/api/v1/system/info", axum::routing::get(system::get_info))
            .route(
                "/api/v1/system/overview",
                axum::routing::get(system::get_overview),
            )
            .route(
                "/api/v1/messages/stats",
                axum::routing::get(forwarding::get_message_stats),
            )
            .route("/claim", axum::routing::get(crate::fleet_invite::claim))
            .route("/feed", axum::routing::get(crate::fleet_feed::read))
            .route("/disconnect", axum::routing::post(pause))
            .layer(axum::middleware::from_fn(
                |req: axum::extract::Request, next: axum::middleware::Next| async move {
                    if paused() {
                        return Err(axum::http::StatusCode::FORBIDDEN);
                    }
                    Ok(next.run(req).await)
                },
            ))
            .with_state(state);
        let Ok(listener) = TcpListener::bind("127.0.0.1:10556").await else {
            tracing::error!("Fleet VPN listener unavailable");
            return;
        };
        if let Err(err) = axum::serve(Restricted(listener), app).await {
            tracing::error!("Fleet VPN: {err}")
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rank_and_identity() {
        let mut data = serde_json::json!({"BackendState":"Running","Self":{"ID":"me"},"Peer":{
            "key":{"ID":"trusted","CurAddr":"203.0.113.2:41641","RxBytes":42,"TailscaleIPs":["100.64.0.5"]},
            "other":{"ID":"other","TailscaleIPs":["100.64.0.6"]},
            "invalid":{"ID":"bad","TailscaleIPs":["192.168.1.2"]}}});
        let ip = "100.64.0.5".parse().unwrap();
        let secondary = parse("trusted".into(), &data);
        assert!(secondary.allows(ip));
        assert!(!secondary.allows("100.64.0.6".parse().unwrap()));
        assert!(secondary.target("other").is_none());
        let primary = parse("self".into(), &data);
        assert!(!primary.allows(ip));
        assert_eq!(primary.target("trusted").unwrap().ip, ip);
        let link = &primary.target("trusted").unwrap().link;
        assert!(link.direct);
        assert_eq!(link.rx_bytes, Some(42));
        assert!(!serde_json::to_string(link).unwrap().contains("203.0.113"));
        assert!(primary.target("bad").is_none());
        data["Peer"]["key"]["ID"] = "replacement".into();
        assert!(!parse("trusted".into(), &data).allows(ip));
        assert!(parse("self".into(), &data).target("trusted").is_none());
        data["BackendState"] = "Stopped".into();
        assert!(parse("self".into(), &data).target("replacement").is_none());
        assert!(!parse("replacement".into(), &data).allows(ip));
    }
}
