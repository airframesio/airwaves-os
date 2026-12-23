//! A secondary exports only local decoder events to its designated primary.
//! Pulling keeps the same one-way network grant as health polling. The
//! primary acknowledges a batch only after local ingestion.
use crate::{
    domain::{DecodedMessage, ForwardingConfig, ForwardingMode},
    fleet_vpn,
    handlers::{fleet::FleetNode, forwarding},
    ports::ConfigPort,
    AppState,
};
use axum::{
    extract::{Query, State},
    Json,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    sync::{LazyLock, Mutex},
    time::Duration,
};

pub const TARGET: &str = "fleet-vpn";
#[derive(Default)]
struct Outbox {
    enabled: bool,
    persist: bool,
    generation: u64,
    selected: Option<Vec<String>>,
    queue: VecDeque<DecodedMessage>,
    dropped: u64,
}
static OUTBOX: LazyLock<Mutex<Outbox>> = LazyLock::new(Default::default);
pub fn backlog() -> (usize, u64) {
    let q = OUTBOX.lock().unwrap_or_else(|e| e.into_inner());
    (q.queue.len(), q.dropped)
}
pub fn local(msg: &DecodedMessage) {
    let mut q = OUTBOX.lock().unwrap_or_else(|e| e.into_inner());
    if q.enabled
        && q.selected
            .as_ref()
            .is_none_or(|ids| ids.contains(&msg.decoder))
    {
        if q.queue.len() >= 1000 {
            q.queue.pop_front();
            q.dropped += 1
        }
        q.queue.push_back(msg.clone());
    }
}
fn active(f: &ForwardingConfig) -> bool {
    f.enabled && f.target_ip == TARGET && f.mode != ForwardingMode::Disabled
}
// Serialize forwarding writes through their in-memory application, including
// feed polls that refresh the outbox configuration from disk.
pub(crate) static SETTINGS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
mod checkpoint;
pub use checkpoint::restore;
pub fn stop() {
    let mut q = OUTBOX.lock().unwrap_or_else(|e| e.into_inner());
    *q = Outbox {
        generation: q.generation.wrapping_add(1),
        ..Outbox::default()
    };
    checkpoint::clear();
}
pub fn set_persistence(enabled: bool) {
    let mut q = OUTBOX.lock().unwrap_or_else(|e| e.into_inner());
    q.persistence(enabled);
    if !q.persist {
        checkpoint::clear();
    }
}
pub fn configure(f: &ForwardingConfig) {
    let mut q = OUTBOX.lock().unwrap_or_else(|e| e.into_inner());
    q.generation = q.generation.wrapping_add(1);
    q.enabled = active(f) && !fleet_vpn::paused();
    q.persist = q.enabled && f.persist_queue;
    q.selected = (f.mode == ForwardingMode::Selective).then(|| f.decoders.clone());
    checkpoint::clear();
    q.queue.clear();
}
#[derive(Deserialize)]
pub struct Ack {
    after: Option<String>,
}
#[derive(Serialize, Deserialize)]
pub struct Batch {
    messages: Vec<DecodedMessage>,
}

impl Outbox {
    fn persistence(&mut self, enabled: bool) {
        self.generation = self.generation.wrapping_add(1);
        self.persist = self.enabled && enabled && !fleet_vpn::paused();
    }

    fn batch(&mut self, f: &ForwardingConfig, after: Option<&str>) -> (Batch, u64) {
        if !active(f) || fleet_vpn::paused() {
            self.queue.clear();
            self.enabled = false;
            return (Batch { messages: vec![] }, 0);
        }
        self.enabled = true;
        self.persist = f.persist_queue;
        self.selected = (f.mode == ForwardingMode::Selective).then(|| f.decoders.clone());
        self.queue
            .retain(|m| f.mode == ForwardingMode::All || f.decoders.contains(&m.decoder));
        let count = after
            .and_then(|id| self.queue.iter().position(|m| m.id == id))
            .map_or(0, |i| i + 1);
        self.queue.drain(..count);
        let messages = self.queue.iter().take(200).cloned().collect();
        (Batch { messages }, count as u64)
    }
}
pub async fn read(
    State(state): State<AppState>,
    Query(ack): Query<Ack>,
) -> Result<Json<Batch>, crate::AppError> {
    let _settings = SETTINGS.lock().await;
    let Json(f) = forwarding::get_forwarding_config(State(state.clone())).await?;
    let mut q = OUTBOX.lock().unwrap_or_else(|e| e.into_inner());
    let (batch, count) = q.batch(&f, ack.after.as_deref());
    let mut stats = state
        .forwarding_stats
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    stats.messages_failed += std::mem::take(&mut q.dropped);
    if count > 0 {
        stats.messages_forwarded += count;
        stats.last_forwarded = Some(chrono::Utc::now().to_rfc3339());
    }
    Ok(Json(batch))
}
async fn paired(state: &AppState) -> Vec<FleetNode> {
    let Ok(cfg) = state.config.read_config().await else {
        return vec![];
    };
    serde_json::from_value(cfg.apps["fleet_peers"].clone()).unwrap_or_default()
}
async fn pull(
    state: &AppState,
    client: &reqwest::Client,
    ip: std::net::Ipv4Addr,
    id: &str,
    after: Option<&String>,
) -> Option<String> {
    let mut req = client.get(format!("http://{ip}:9443/feed"));
    if let Some(ack) = after {
        req = req.query(&[("after", ack)])
    }
    let mut res = req.send().await.ok()?.error_for_status().ok()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 16 * 1024 * 1024 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    if fleet_vpn::paused() {
        return None;
    }
    let mut batch: Batch = serde_json::from_slice(&bytes).ok()?;
    let last = batch.messages.last()?.id.clone();
    let node = paired(state)
        .await
        .into_iter()
        .find(|p| p.vpn_id.as_deref() == Some(id))?;
    for m in &mut batch.messages {
        m.source_node = node.id.clone()
    }
    let _ = forwarding::receive(state, batch.messages).ok()?;
    Some(last)
}

pub async fn run(state: AppState) {
    let mut cursors = HashMap::<String, String>::new();
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let Some(n) = fleet_vpn::network().await else {
            return;
        };
        if !n.ready || n.role != "primary" {
            continue;
        }
        let Ok(client) = fleet_vpn::client() else {
            continue;
        };
        crate::fleet_invite::accept(&state, &n, &client).await;
        let nodes = paired(&state).await;
        cursors.retain(|id, _| nodes.iter().any(|p| p.vpn_id.as_ref() == Some(id)));
        let jobs = nodes.iter().filter_map(|p| {
            let id = p.vpn_id.as_ref()?;
            let ip = n.target(id)?.ip;
            let job = pull(&state, &client, ip, id, cursors.get(id));
            Some(async move { (id, job.await) })
        });
        for (id, last) in futures::future::join_all(jobs).await {
            if let Some(last) = last {
                cursors.insert(id.clone(), last);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ack_only_after_delivery_and_fail_closed() {
        let mut q = Outbox::default();
        let mut f = ForwardingConfig {
            persist_queue: false,
            enabled: true,
            target_ip: TARGET.into(),
            target_port: 9443,
            mode: ForwardingMode::Selective,
            decoders: vec!["xng".into()],
        };
        for id in ["a", "b", "c"] {
            q.queue.push_back(DecodedMessage {
                id: id.into(),
                decoder: if id == "b" { "other" } else { "xng" }.into(),
                timestamp: String::new(),
                source_node: String::new(),
                message_type: String::new(),
                raw: String::new(),
                frequency: None,
                signal_level: None,
                metadata: serde_json::Value::Null,
            });
        }
        assert_eq!(q.batch(&f, None).0.messages.len(), 2);
        q.persistence(true);
        assert!(q.persist);
        q.persistence(false);
        assert!(!q.persist);
        assert_eq!(q.queue.len(), 2);
        assert_eq!(q.selected.as_deref(), Some(f.decoders.as_slice()));
        assert_eq!(q.batch(&f, Some("unknown")).1, 0);
        assert_eq!(q.batch(&f, Some("a")).0.messages[0].id, "c");
        f.target_ip = "192.168.1.1".into();
        assert!(q.batch(&f, None).0.messages.is_empty());
        assert!(q.queue.is_empty());
    }
}
