//! AW-101. Assign identity once, at the first manager observation. A forwarder
//! copies the DecodedMessage unchanged, including older nodes' opaque IDs.
//! Distinct receptions of the same payload must never collapse into one.
use sha2::{Digest, Sha256};
use std::sync::OnceLock;
use uuid::Uuid;

static NODE: OnceLock<String> = OnceLock::new();

/// Freeze the device identity before starting collectors. On a damaged or
/// unprovisioned device, use a process namespace instead of a shared hostname.
pub fn set_node(device: &str) {
    if NODE.get().is_none() && !device.trim().is_empty() {
        let _ = NODE.set(device.to_owned());
    }
}

pub fn observation(decoder: &str, receiver: &str, session: &str, record: &str) -> String {
    // The temporary namespace must not fill NODE. Configuration may be
    // repaired after the first observation.
    static FALLBACK: OnceLock<String> = OnceLock::new();
    let node = NODE
        .get()
        .unwrap_or_else(|| FALLBACK.get_or_init(|| Uuid::new_v4().to_string()));
    encode(node, decoder, receiver, session, record)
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
    observation(decoder, receiver, session, &Uuid::new_v4().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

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
