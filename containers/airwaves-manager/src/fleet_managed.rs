//! Opt-in pilot. Provisioning is outside the mutable config/backup and relay.
use crate::{
    backup::config_dir,
    fleet_invite::{alias, secret},
    fleet_vpn, AppError,
};
use axum::{
    http::{header, HeaderMap},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{fs, os::unix::fs::DirBuilderExt, time::Duration};
use uuid::Uuid;

const CONFIG: &str = "/run/secrets/fleet.json";
#[derive(Deserialize)]
struct Pilot {
    broker: String,
    server: String,
    token: String,
    approval: String,
    role: String,
    ca: Option<String>,
}
fn pilot() -> Option<Pilot> {
    let p: Pilot = serde_json::from_slice(&fs::read(CONFIG).ok()?).ok()?;
    (p.approval.len() >= 32
        && p.token.len() >= 32
        && p.token != p.approval
        && matches!(p.role.as_str(), "primary" | "secondary")
        && [&p.broker, &p.server].iter().all(|s| {
            reqwest::Url::parse(s).is_ok_and(|u| {
                u.scheme() == "https"
                    && u.host().is_some()
                    && u.username().is_empty()
                    && u.password().is_none()
                    && u.query().is_none()
                    && u.fragment().is_none()
                    && u.path() == "/"
            })
        }))
    .then_some(p)
}
pub fn role() -> Option<String> {
    pilot().map(|p| p.role)
}
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
fn denied() -> AppError {
    AppError::BadRequest(
        "Check the device approval secret, role and pairing code. Codes expire after five minutes."
            .into(),
    )
}
#[derive(Deserialize)]
pub struct Request {
    action: String,
    code: Option<String>,
    node: Option<String>,
}
pub async fn pair(
    headers: HeaderMap,
    Json(req): Json<Request>,
) -> Result<impl axum::response::IntoResponse, AppError> {
    let p = pilot().ok_or_else(denied)?;
    if headers
        .get("x-fleet-approval")
        .and_then(|v| v.to_str().ok())
        != Some(p.approval.as_str())
    {
        return Err(denied());
    }
    let _guard = LOCK.try_lock().map_err(|_| denied())?;
    let dir = config_dir().join("fleet-vpn");
    let nonce = Uuid::new_v4();
    let mut body = json!({"action":req.action});
    match req.action.as_str() {
        "primary" if p.role == "primary" && !dir.try_exists()? => {}
        "join" if p.role == "secondary" && !dir.try_exists()? => {
            let code = req.code.ok_or_else(denied)?;
            if code.len() != 20 || !code.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(denied());
            }
            body["code"] = json!(code.to_ascii_lowercase());
        }
        "invite" | "revoke" if p.role == "primary" => {
            let n = fleet_vpn::network()
                .await
                .filter(|n| n.role == "primary" && (n.ready || req.action == "revoke"))
                .ok_or_else(denied)?;
            if fs::read_to_string(dir.join("server"))?.trim() != p.server {
                return Err(denied());
            }
            if req.action == "revoke" {
                let id = req.node.ok_or_else(denied)?;
                let peer = n
                    .peers
                    .iter()
                    .find(|peer| peer.id == id)
                    .ok_or_else(denied)?;
                body["node"] = json!(peer.id);
            } else {
                body["nonce"] = json!(nonce)
            }
            body["primary"] = json!(n.node_id);
        }
        _ => return Err(denied()),
    }
    let mut client = reqwest::Client::builder()
        .no_proxy()
        .https_only(true)
        .timeout(Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::none());
    if let Some(ca) = p.ca {
        client = client.add_root_certificate(
            reqwest::Certificate::from_pem(&fs::read(ca)?).map_err(|_| denied())?,
        )
    }
    let res = client
        .build()
        .map_err(|_| denied())?
        .post(format!("{}/pair", p.broker.trim_end_matches('/')))
        .bearer_auth(p.token)
        .json(&body)
        .send()
        .await
        .map_err(|_| AppError::Internal("Fleet coordinator unavailable".into()))?;
    if !res.status().is_success() {
        return Err(denied());
    }
    let answer: Value = res.json().await.map_err(|_| denied())?;
    let mut result = json!({"accepted":true});
    match req.action.as_str() {
        "invite" => {
            let code = answer["code"]
                .as_str()
                .filter(|s| s.len() == 20 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or_else(denied)?;
            let pending = dir.join("pending");
            fs::create_dir_all(&pending)?;
            secret(
                pending.join(alias(nonce)),
                &format!("{} {}", nonce, chrono::Utc::now().timestamp() + 600),
            )?;
            result["code"] = json!(code);
        }
        "revoke" => {
            if answer["revoked"] != true {
                return Err(denied());
            }
        }
        _ => {
            let key = answer["key"]
                .as_str()
                .filter(|k| !k.is_empty() && !k.contains(char::is_whitespace))
                .ok_or_else(denied)?;
            let base = config_dir().join("fleet-managed-staging");
            fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&base)?;
            let staging = base.join(nonce.to_string());
            fs::DirBuilder::new().mode(0o700).create(&staging)?;
            let install = || -> Result<(), AppError> {
                if req.action == "join" {
                    let primary = answer["primary"]
                        .as_str()
                        .filter(|s| {
                            !s.is_empty()
                                && *s != "self"
                                && s.bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                        })
                        .ok_or_else(denied)?;
                    let id = answer["nonce"]
                        .as_str()
                        .and_then(|s| s.parse::<Uuid>().ok())
                        .ok_or_else(denied)?;
                    secret(staging.join("primary"), primary)?;
                    secret(staging.join("claim"), &id.to_string())?;
                    secret(staging.join("hostname"), &alias(id))?;
                } else {
                    secret(staging.join("primary"), "self")?
                }
                secret(staging.join("server"), &p.server)?;
                secret(staging.join("auth-key"), key)?;
                if dir.try_exists()? {
                    return Err(denied());
                }
                fs::rename(&staging, dir)?;
                Ok(())
            };
            if let Err(e) = install() {
                let _ = fs::remove_dir_all(staging);
                return Err(e);
            }
        }
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)))
}
