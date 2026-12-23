//! A local owner moves a short-lived, single-use enrollment key to a new
//! secondary. Never put an enrollment credential on the normal HTTP router.
use crate::{backup::config_dir, fleet_vpn, handlers::fleet, AppState};
use axum::{extract::State, Json};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Read,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
struct Ticket {
    primary: String,
    server: String,
    key: String,
    nonce: Uuid,
    expires: i64,
}
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
pub(crate) fn alias(id: Uuid) -> String {
    use sha2::{Digest, Sha256};
    format!("aw-{:x}", Sha256::digest(id.as_bytes()))[..23].to_owned()
}
fn valid(t: &Ticket) -> bool {
    (now()..=now() + 900).contains(&t.expires)
        && !t.primary.is_empty()
        && t.primary != "self"
        && t.primary
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        && !t.key.is_empty()
        && !t.key.contains(char::is_whitespace)
        && (t.server.is_empty()
            || reqwest::Url::parse(&t.server).is_ok_and(|u| {
                u.scheme() == "https"
                    && u.host_str().is_some()
                    && u.username().is_empty()
                    && u.password().is_none()
                    && u.query().is_none()
                    && u.fragment().is_none()
            }))
}
pub(crate) fn secret(path: std::path::PathBuf, value: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    writeln!(f, "{value}")
}

pub async fn command(mode: &str) -> anyhow::Result<()> {
    let dir = config_dir().join("fleet-vpn");
    let mut input = String::new();
    std::io::stdin().take(8193).read_to_string(&mut input)?;
    anyhow::ensure!(input.len() <= 8192, "Input too long");
    if mode == "invite" {
        let n = fleet_vpn::network()
            .await
            .ok_or_else(|| anyhow::anyhow!("Enroll this primary first"))?;
        anyhow::ensure!(n.ready && n.role == "primary", "Primary is not connected");
        let t = Ticket {
            primary: n.node_id,
            server: fs::read_to_string(dir.join("server"))?.trim().into(),
            key: input.trim().into(),
            nonce: Uuid::new_v4(),
            expires: now() + 900,
        };
        anyhow::ensure!(valid(&t), "Check the coordinator and one-use key");
        let pending = dir.join("pending");
        fs::create_dir_all(&pending)?;
        secret(
            pending.join(alias(t.nonce)),
            &format!("{} {}", t.nonce, t.expires),
        )?;
        println!("AW1.{}", URL_SAFE_NO_PAD.encode(serde_json::to_vec(&t)?));
    } else {
        let t: Ticket = input
            .trim()
            .strip_prefix("AW1.")
            .and_then(|v| URL_SAFE_NO_PAD.decode(v).ok())
            .and_then(|v| serde_json::from_slice(&v).ok())
            .ok_or_else(|| anyhow::anyhow!("Invalid Fleet invitation"))?;
        anyhow::ensure!(valid(&t), "Invalid or expired invitation");
        let staging = config_dir().join("fleet-vpn-staging");
        anyhow::ensure!(!dir.try_exists()?, "Device already enrolled");
        fs::DirBuilder::new().mode(0o700).create(&staging)?;
        secret(staging.join("primary"), &t.primary)?;
        secret(staging.join("server"), &t.server)?;
        secret(staging.join("auth-key"), &t.key)?;
        secret(staging.join("claim"), &t.nonce.to_string())?;
        secret(staging.join("hostname"), &alias(t.nonce))?;
        fs::rename(staging, dir)?;
        println!("Restart the manager to complete pairing.");
    }
    Ok(())
}

pub async fn claim() -> Json<Option<Uuid>> {
    Json(
        fs::read_to_string(config_dir().join("fleet-vpn/claim"))
            .ok()
            .and_then(|s| s.trim().parse().ok()),
    )
}

pub async fn accept(state: &AppState, n: &fleet_vpn::Network, client: &reqwest::Client) {
    let Ok(files) = fs::read_dir(config_dir().join("fleet-vpn/pending")) else {
        return;
    };
    for entry in files.flatten() {
        let path = entry.path();
        if path.extension().is_some() {
            continue;
        }
        let Ok(s) = fs::read_to_string(&path) else {
            continue;
        };
        let Some((nonce, exp)) = s.trim().split_once(' ') else {
            continue;
        };
        let Ok(id) = nonce.parse::<Uuid>() else {
            continue;
        };
        if exp.parse::<i64>().unwrap_or_default() < now() {
            let _ = fs::remove_file(path);
            continue;
        }
        let name = alias(id);
        for p in n.peers.iter().filter(|p| p.hostname == name) {
            let Ok(res) = client
                .get(format!("http://{}:9443/claim", p.ip))
                .send()
                .await
            else {
                continue;
            };
            if res.json::<Uuid>().await.ok() != Some(id)
                || exp.parse::<i64>().unwrap_or_default() < now()
            {
                continue;
            }
            // Consume before publishing the normal Fleet record. Never re-add
            // an unpaired peer from an old ticket, even after a restart.
            let used = path.with_extension("used");
            if fs::rename(&path, &used).is_err() {
                break;
            }
            let request = fleet::PairRequest {
                ip: p.id.clone(),
                name: None,
            };
            if fleet::pair_node(State(state.clone()), Json(request))
                .await
                .is_err()
            {
                let _ = fs::rename(used, &path);
            } else {
                let _ = fs::remove_file(used);
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_bad_invites() {
        let mut t = Ticket {
            primary: "node1".into(),
            server: "https://coord.example".into(),
            key: "test".into(),
            nonce: Uuid::new_v4(),
            expires: now() + 300,
        };
        assert!(valid(&t));
        t.expires = now() - 1;
        assert!(!valid(&t));
        t.expires = now() + 300;
        t.server = "http://coord.example".into();
        assert!(!valid(&t));
        t.server.clear();
        t.primary = "self".into();
        assert!(!valid(&t));
    }
}
