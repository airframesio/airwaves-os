//! Optional bounded, best-effort recovery for the pinned primary only.
use super::*;
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, path::PathBuf};
const LIMIT: usize = 8 * 1024 * 1024;
#[derive(Serialize, Deserialize)]
struct Snapshot {
    primary: String,
    messages: VecDeque<DecodedMessage>,
}
fn path() -> PathBuf {
    crate::backup::config_dir().join("fleet-vpn/outbox.json")
}
pub(super) fn clear() {
    for file in [path(), path().with_extension("tmp")] {
        if let Err(err) = fs::remove_file(file) {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("Fleet queue cleanup failed: {err}")
            }
        }
    }
}
fn decode(data: &[u8], primary: &str) -> Option<VecDeque<DecodedMessage>> {
    if data.len() > LIMIT {
        return None;
    }
    let s: Snapshot = serde_json::from_slice(data).ok()?;
    (s.primary == primary && s.messages.len() <= 1000).then_some(s.messages)
}
pub async fn restore(state: &AppState) {
    let _ = fs::remove_file(path().with_extension("tmp"));
    if let Some(primary) = fleet_vpn::policy().filter(|p| !p.is_empty() && p != "self") {
        if let Ok(Json(f)) = forwarding::get_forwarding_config(State(state.clone())).await {
            let mut q = OUTBOX.lock().unwrap_or_else(|e| e.into_inner());
            q.enabled = active(&f) && !fleet_vpn::paused();
            q.selected = (f.mode == ForwardingMode::Selective).then(|| f.decoders.clone());
            q.persist = q.enabled && f.persist_queue;
            if q.persist {
                if let Some(mut saved) = fs::metadata(path())
                    .ok()
                    .filter(|m| m.len() <= LIMIT as u64)
                    .and_then(|_| fs::read(path()).ok())
                    .and_then(|data| decode(&data, &primary))
                {
                    saved.retain(|m| {
                        q.selected
                            .as_ref()
                            .is_none_or(|ids| ids.contains(&m.decoder))
                    });
                    q.queue = saved;
                }
            } else {
                clear()
            }
        }
    }
    tokio::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            if let Ok(Err(err)) = tokio::task::spawn_blocking(save).await {
                tracing::warn!("Fleet queue checkpoint failed: {err}");
            }
        }
    });
}
fn save() -> std::io::Result<()> {
    let q = OUTBOX.lock().unwrap_or_else(|e| e.into_inner());
    if !q.enabled || !q.persist {
        return Ok(());
    }
    if q.queue.is_empty() || fleet_vpn::paused() {
        clear();
        return Ok(());
    }
    let Some(primary) = fleet_vpn::policy().filter(|p| !p.is_empty() && p != "self") else {
        return Ok(());
    };
    let generation = q.generation;
    let snapshot = Snapshot {
        primary,
        messages: q.queue.clone(),
    };
    drop(q);
    let data = serde_json::to_vec(&snapshot)?;
    let file = path();
    let tmp = file.with_extension("tmp");
    let mut out = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        if data.len() > LIMIT {
            return Err(std::io::Error::other("Queue exceeds 8 MiB"));
        }
        out.write_all(&data)?;
        out.sync_all()?;
        let q = OUTBOX.lock().unwrap_or_else(|e| e.into_inner());
        if q.generation == generation
            && q.enabled
            && q.persist
            && !fleet_vpn::paused()
            && fleet_vpn::policy().as_ref() == Some(&snapshot.primary)
        {
            fs::rename(&tmp, &file)?;
        }
        Ok(())
    })();
    let _ = fs::remove_file(tmp);
    result
}
#[test]
fn restore_only_matching_peer() {
    let data = br#"{"primary":"node-a","messages":[]}"#;
    assert!(decode(data, "node-a").is_some());
    assert!(decode(data, "node-b").is_none());
    assert!(decode(b"partial", "node-a").is_none());
}
