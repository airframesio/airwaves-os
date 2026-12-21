//! AW-101. Assign identity once, at the first manager observation. A forwarder
//! copies the DecodedMessage unchanged, including older nodes' opaque IDs.
//! Distinct receptions of the same payload must never collapse into one.
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::sync::{LazyLock, Mutex};
use uuid::Uuid;

static NODE: LazyLock<Mutex<Namespace>> = LazyLock::new(|| Mutex::new(Namespace::default()));

#[derive(Default)]
struct Namespace {
    device: Option<String>,
    fallback: Option<String>,
    // During config recovery retain at least the 1,000-message buffer per
    // deterministic collector. Fresh UDP/log observations never evict them.
    xng: Recent,
    archive: Recent,
}

#[derive(Default)]
struct Recent {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

impl Recent {
    fn remember(&mut self, id: &str) {
        if self.ids.insert(id.to_owned()) {
            self.order.push_back(id.to_owned());
            if self.order.len() > 1000 {
                if let Some(old) = self.order.pop_front() {
                    self.ids.remove(&old);
                }
            }
        }
    }
}

impl Namespace {
    fn set(&mut self, device: &str) {
        if self.device.is_none() && !device.trim().is_empty() {
            self.device = Some(device.to_owned());
        }
    }

    fn id(&mut self, decoder: &str, receiver: &str, session: &str, record: &str) -> String {
        // Most devices have an identity before the first observation.
        if self.fallback.is_none() {
            if let Some(device) = &self.device {
                return encode(device, decoder, receiver, session, record);
            }
        }
        let fallback = self
            .fallback
            .get_or_insert_with(|| Uuid::new_v4().to_string());
        let old = encode(fallback, decoder, receiver, session, record);
        let recent = if decoder == "xng" {
            &mut self.xng
        } else {
            &mut self.archive
        };
        if let Some(device) = &self.device {
            if !recent.ids.contains(&old) {
                return encode(device, decoder, receiver, session, record);
            }
        } else {
            recent.remember(&old);
        }
        old
    }
}

pub fn set_node(device: &str) {
    NODE.lock().unwrap_or_else(|e| e.into_inner()).set(device);
}

pub fn observation(decoder: &str, receiver: &str, session: &str, record: &str) -> String {
    NODE.lock()
        .unwrap_or_else(|e| e.into_inner())
        .id(decoder, receiver, session, record)
}

fn encode(node: &str, decoder: &str, receiver: &str, session: &str, record: &str) -> String {
    // Keep serial numbers and device identifiers out of the public ID.
    // Lengths prevent delimiters in user-defined names from merging fields.
    let mut hash = Sha256::new();
    for field in [node, decoder, receiver, session, record] {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    format!("aw1-{:x}", hash.finalize())
}

/// UDP and log records lack an upstream event number. Mint a fresh ID per
/// observation, even when two messages have identical payloads.
pub fn fresh(decoder: &str, receiver: &str, session: &str) -> String {
    let mut state = NODE.lock().unwrap_or_else(|e| e.into_inner());
    let Namespace {
        device, fallback, ..
    } = &mut *state;
    let node = device
        .as_ref()
        .unwrap_or_else(|| fallback.get_or_insert_with(|| Uuid::new_v4().to_string()));
    encode(
        node,
        decoder,
        receiver,
        session,
        &Uuid::new_v4().to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_preserves_backfill_and_scopes_new_records_to_the_device() {
        let mut state = Namespace::default();
        let before = state.id("xng", "rx", "boot", "1");
        state.set("node");
        assert_eq!(before, state.id("xng", "rx", "boot", "1"));
        assert_eq!(
            state.id("xng", "rx", "boot", "2"),
            encode("node", "xng", "rx", "boot", "2")
        );
    }

    #[test]
    fn every_part_of_the_scope_matters() {
        let id = encode("node", "app", "radio:1", "s", "7");
        assert_eq!(id, encode("node", "app", "radio:1", "s", "7"));
        for other in [
            encode("other", "app", "radio:1", "s", "7"),
            encode("node", "other", "radio:1", "s", "7"),
            encode("node", "app", "radio:2", "s", "7"),
            encode("node", "app", "radio:1", "s2", "7"),
            encode("node", "app", "radio:1", "s", "8"),
            encode("node", "app", "radio", "1:s", "7"),
        ] {
            assert_ne!(id, other);
        }
        assert!(!id.contains("radio"));
    }
}
