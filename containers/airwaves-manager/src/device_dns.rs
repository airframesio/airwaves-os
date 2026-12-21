//! Optional names for the feeder's private LAN address. Airframes owns the
//! registration and zone list. Only an explicit PUT here can create a claim.
//! No preferences or addresses to restore on another device from a backup.

use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const RENEW_AFTER: Duration = Duration::from_secs(600);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    label: String,
    domains: Vec<String>,
}

impl Settings {
    fn valid(&self) -> bool {
        let s = &self.label;
        !self.domains.is_empty()
            && (1..=63).contains(&s.len())
            && !s.starts_with('-')
            && !s.ends_with('-')
            && !s.starts_with("xn--")
            && !s.bytes().all(|b| b.is_ascii_digit())
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Status {
    #[serde(skip_deserializing)]
    linked: bool,
    available: bool,
    domains: Vec<String>,
    label: Option<String>,
    selected: Vec<String>,
    address: Option<Ipv4Addr>,
    status: String,
    error: Option<String>,
}

impl Status {
    fn disabled(linked: bool) -> Self {
        Self {
            linked,
            status: "disabled".into(),
            ..Self::default()
        }
    }

    fn reply(self) -> Response {
        ([("cache-control", "no-store")], Json(self)).into_response()
    }
}

fn route_address(route: &Value) -> Option<Ipv4Addr> {
    let first = route.get(0)?;
    let dev = first.get("dev")?.as_str()?;
    if dev == "lo"
        || [
            "docker",
            "veth",
            "br-",
            "tun",
            "tap",
            "wg",
            "tailscale",
            "ppp",
            "vpn",
            "ipsec",
        ]
        .iter()
        .any(|p| dev.starts_with(p))
    {
        return None;
    }
    let ip: Ipv4Addr = first.get("prefsrc")?.as_str()?.parse().ok()?;
    ip.is_private().then_some(ip)
}

async fn lan_address() -> Option<Ipv4Addr> {
    // A container's own eth0 is a private address too. Never publish it.
    if std::path::Path::new("/.dockerenv").exists()
        && !std::env::var("HOST_VIA_NSENTER")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    let route = tokio::task::spawn_blocking(crate::handlers::fleet::primary_route)
        .await
        .ok()??;
    route_address(&route)
}

/// Keep the bearer token and raw upstream error details out of local replies.
async fn request(token: &str, method: Method, body: Option<Value>) -> Result<Status, StatusCode> {
    request_at(&crate::airframes::api_base(), token, method, body).await
}

async fn request_at(
    base: &str,
    token: &str,
    method: Method,
    body: Option<Value>,
) -> Result<Status, StatusCode> {
    let suffix = if method == Method::POST {
        "/refresh"
    } else {
        ""
    };
    let url = format!("{base}/devices/self/dns{suffix}");
    let mut req = crate::airframes::http()
        .request(method.clone(), url)
        .bearer_auth(token)
        .timeout(Duration::from_secs(8));
    if let Some(body) = body {
        req = req.json(&body);
    }
    let resp = req.send().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
    match resp.status() {
        // Upgrading the OS before the API should not break account settings.
        StatusCode::NOT_FOUND if method == Method::GET => Ok(Status::disabled(true)),
        code if !code.is_success() => Err(code),
        _ => {
            let mut state = resp
                .json::<Status>()
                .await
                .map_err(|_| StatusCode::BAD_GATEWAY)?;
            state.linked = true;
            Ok(state)
        }
    }
}

fn error(code: StatusCode, message: &str) -> Response {
    (
        code,
        Json(json!({ "error": message, "status": code.as_u16() })),
    )
        .into_response()
}

fn failure(code: StatusCode) -> Response {
    match code {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            error(code, "Link this feeder to an Airframes account first.")
        }
        StatusCode::CONFLICT => error(
            code,
            "That name is taken on a selected domain. Choose another name or change the selection.",
        ),
        StatusCode::BAD_REQUEST => error(
            code,
            "Check the feeder name and select an available domain.",
        ),
        StatusCode::TOO_MANY_REQUESTS => error(code, "Please wait a minute before trying again."),
        _ => error(
            StatusCode::BAD_GATEWAY,
            "Could not reach the Airframes DNS service. Try again shortly.",
        ),
    }
}

pub async fn get() -> Response {
    let Some(token) = crate::netinstall::device_token().await else {
        return Status::disabled(false).reply();
    };
    match request(&token, Method::GET, None).await {
        Ok(state) => state.reply(),
        Err(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => Status::disabled(false).reply(),
        Err(code) => failure(code),
    }
}

pub async fn put(Json(settings): Json<Settings>) -> Response {
    if !settings.valid() {
        return failure(StatusCode::BAD_REQUEST);
    }
    let Some(address) = lan_address().await else {
        return error(StatusCode::BAD_REQUEST, "No private IPv4 address found. Connect this feeder to your local network and try again.");
    };
    change(
        Method::PUT,
        Some(json!({
            "label": settings.label,
            "domains": settings.domains,
            "address": address,
        })),
    )
    .await
}

pub async fn delete() -> Response {
    change(Method::DELETE, None).await
}

// Serialize writes and refreshes. Invalidate before sending, so even a dropped
// DELETE response causes a fresh consent check before sending another address.
async fn change(method: Method, body: Option<Value>) -> Response {
    let mut lease = LEASE.lock().await;
    *lease = None;
    let Some(token) = crate::netinstall::device_token().await else {
        return failure(StatusCode::UNAUTHORIZED);
    };
    match request(&token, method, body).await {
        Ok(state) => {
            *lease = Some(Lease::new(&token, &state, Publication::sent(state.address)));
            state.reply()
        }
        Err(code) => failure(code),
    }
}

// In-memory only. A new device token must discover its own settings.
static LEASE: Mutex<Option<Lease>> = Mutex::const_new(None);

// Discovering an existing claim is different from having withdrawn it.
// After startup, send one explicit null if there is no eligible route.
#[derive(PartialEq)]
enum Publication {
    Unknown,
    Suspended,
    Published(Ipv4Addr),
}

impl Publication {
    fn sent(address: Option<Ipv4Addr>) -> Self {
        address.map_or(Self::Suspended, Self::Published)
    }
}

struct Lease {
    token: String,
    retry_discovery: bool,
    enabled: bool,
    last_sent: Publication,
    checked: Instant,
}

impl Lease {
    fn new(token: &str, state: &Status, last_sent: Publication) -> Self {
        Self {
            token: token.to_owned(),
            retry_discovery: !state.available && !state.selected.is_empty(),
            enabled: state.available && !state.selected.is_empty(),
            last_sent,
            checked: Instant::now(),
        }
    }

    fn current(&self, token: &str) -> bool {
        self.token == token && (!self.retry_discovery || self.checked.elapsed() < RENEW_AFTER)
    }

    fn due(&self, address: Option<Ipv4Addr>) -> bool {
        self.enabled
            && (self.last_sent != Publication::sent(address)
                || (address.is_some() && self.checked.elapsed() >= RENEW_AFTER))
    }
}

/// Called only after an authenticated heartbeat. No further requests or
/// address lookups for a linked feeder with DNS turned off.
pub async fn sync(token: &str) {
    let Ok(mut lease) = LEASE.try_lock() else {
        return;
    };
    if !lease.as_ref().is_some_and(|s| s.current(token)) {
        *lease = match request(token, Method::GET, None).await {
            Ok(state) => Some(Lease::new(token, &state, Publication::Unknown)),
            Err(_) => None,
        };
    }
    let Some(active) = lease.as_ref().filter(|s| s.enabled) else {
        return;
    };
    // Suspend on loss of a private route instead of leaving the old address
    // in DNS. Keep the selection and republish on the next eligible heartbeat.
    let address = lan_address().await;
    if !active.due(address) || crate::netinstall::device_token().await.as_deref() != Some(token) {
        return;
    }
    *lease = match request(token, Method::POST, Some(json!({ "address": address }))).await {
        Ok(state) => Some(Lease::new(token, &state, Publication::sent(address))),
        Err(code) => {
            tracing::warn!("Airframes DNS refresh failed ({code}), rechecking on next heartbeat");
            None
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_input_cannot_supply_an_address() {
        let parse = |label: &str| {
            serde_json::from_value::<Settings>(json!({
                "label": label, "domains": ["d.example.org"]
            }))
            .unwrap()
            .valid()
        };
        assert!(parse("a"));
        assert!(parse("barn-2"));
        assert!(parse(&"x".repeat(63)));
        for label in [
            "",
            "123",
            "xn--test",
            "-barn",
            "barn-",
            "barn.test",
            "a b",
            "A",
            &"x".repeat(64),
        ] {
            assert!(!parse(label));
        }
        assert!(serde_json::from_value::<Settings>(json!({
            "label": "barn", "domains": ["d.example.org"], "address": "192.168.0.1"
        }))
        .is_err());
        assert!(!Settings {
            label: "barn".into(),
            domains: vec![]
        }
        .valid());
    }

    #[test]
    fn only_the_private_host_route_is_eligible() {
        let route = |dev: &str, ip: &str| route_address(&json!([{"dev":dev, "prefsrc":ip}]));
        for ip in ["10.0.0.5", "172.16.0.2", "172.31.255.3", "192.168.1.4"] {
            assert_eq!(route("wlan0", ip), ip.parse().ok());
        }
        for ip in [
            "127.0.0.1",
            "172.32.0.1",
            "172.15.0.1",
            "8.8.8.8",
            "169.254.1.1",
            "::1",
            "unknown",
        ] {
            assert!(route("eth0", ip).is_none());
        }
        for dev in [
            "docker0",
            "veth123",
            "br-test",
            "tun0",
            "tap0",
            "wg0",
            "tailscale0",
            "ppp0",
            "vpn0",
            "lo",
        ] {
            assert!(route(dev, "172.17.0.1").is_none());
        }
        assert!(route_address(&json!([])).is_none());
    }

    #[test]
    fn refresh_requires_opt_in_and_tracks_address_expiry_and_relink() {
        let ip = Ipv4Addr::new(10, 0, 0, 10);
        let mut state = Status::disabled(true);
        state.available = true;
        for status in ["disabled", "pending", "error"] {
            state.status = status.into();
            assert!(!Lease::new("one", &state, Publication::Unknown).due(Some(ip)));
        }
        state.selected = vec!["d.example.org".into()];
        state.status = "expired".into();
        state.address = Some(ip);
        assert!(Lease::new("one", &state, Publication::Unknown).due(Some(ip)));
        let mut lease = Lease::new("one", &state, Publication::Published(ip));
        assert!(!lease.due(Some(ip)));
        assert!(lease.current("one"));
        assert!(!lease.current("two"));
        assert!(lease.due(Some(Ipv4Addr::new(10, 0, 0, 11))));
        lease.checked -= RENEW_AFTER;
        assert!(lease.due(Some(ip)));
        state.available = false;
        assert!(!Lease::new("one", &state, Publication::Unknown).due(Some(ip)));
    }

    #[test]
    fn losing_the_lan_route_withdraws_once_then_republishes_immediately() {
        let ip = Ipv4Addr::new(192, 168, 0, 30);
        let mut state = Status::disabled(true);
        state.available = true;
        let mut disabled = Lease::new("one", &state, Publication::Unknown);
        disabled.checked -= RENEW_AFTER;
        assert!(!disabled.due(None));
        assert!(disabled.current("one"));
        state.selected = vec!["d.example.org".into()];
        assert!(Lease::new("one", &state, Publication::Unknown).due(None));
        assert!(Lease::new("one", &state, Publication::Published(ip)).due(None));
        let mut suspended = Lease::new("one", &state, Publication::sent(None));
        assert!(!suspended.due(None));
        suspended.checked -= RENEW_AFTER;
        assert!(!suspended.due(None));
        assert!(suspended.due(Some(ip)));
    }

    #[tokio::test]
    async fn request_uses_device_token_and_separate_refresh_endpoint() {
        use axum::body::Bytes;
        use axum::http::{HeaderMap, Uri};
        let router = axum::Router::new().fallback(
            |method: Method, uri: Uri, headers: HeaderMap, bytes: Bytes| async move {
                assert_eq!(headers["authorization"], "Bearer afd_test");
                match (method, uri.path()) {
                    (Method::GET | Method::DELETE, "/devices/self/dns") => {
                        assert!(bytes.is_empty())
                    }
                    (Method::PUT, "/devices/self/dns") => {
                        return StatusCode::CONFLICT.into_response()
                    }
                    (Method::POST, "/devices/self/dns/refresh") => {
                        let payload = serde_json::from_slice::<Value>(&bytes).unwrap();
                        assert!(
                            payload == json!({"address":"10.0.0.5"})
                                || payload == json!({"address":null})
                        );
                    }
                    _ => panic!("unexpected DNS request"),
                }
                Json(json!({
                    "available":true, "domains":["new.example.org"], "selected":[],
                    "status":"disabled", "device_token":"must-not-forward"
                }))
                .into_response()
            },
        );
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", socket.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
        for (method, data) in [
            (Method::GET, None),
            (Method::POST, Some(json!({"address":"10.0.0.5"}))),
            (Method::POST, Some(json!({"address":null}))),
            (Method::DELETE, None),
        ] {
            let state = request_at(&base, "afd_test", method, data).await.unwrap();
            assert!(state.linked);
            assert_eq!(state.domains, ["new.example.org"]);
            assert!(json!(state).get("device_token").is_none());
            assert_eq!(state.reply().headers()["cache-control"], "no-store");
        }
        let conflict = request_at(&base, "afd_test", Method::PUT, Some(json!({}))).await;
        assert_eq!(
            failure(conflict.err().unwrap()).status(),
            StatusCode::CONFLICT
        );
        server.abort();
    }
}
