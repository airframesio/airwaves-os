//! AW-101. Assign identity once, at the first manager observation. A forwarder
//! copies the DecodedMessage unchanged, including older nodes' opaque IDs.
//! Distinct receptions of the same payload must never collapse into one.
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::OnceLock;
use uuid::Uuid;

static NODE: OnceLock<String> = OnceLock::new();

/// Keep the event namespace local to the installation, outside the restorable
/// config. A missing or repaired config must never re-key a backfilled record.
pub fn initialize() {
    NODE.get_or_init(|| {
        local_namespace(&crate::backup::work_dir()).unwrap_or_else(|error| {
            tracing::warn!("Event identity storage unavailable, using a process namespace: {error}");
            Uuid::new_v4().to_string()
        })
    });
}

fn local_namespace(dir: &Path) -> std::io::Result<String> {
    use std::fs;
    use std::io::{ErrorKind, Write};
    let path = dir.join("event-node-id");
    let read = || {
        let raw = fs::read_to_string(&path)?;
        Uuid::parse_str(raw.trim())
            .map(|id| id.to_string())
            .map_err(|_| std::io::Error::new(ErrorKind::InvalidData, "Invalid event namespace"))
    };
    match read() {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        result => return result,
    }
    fs::create_dir_all(dir)?;
    let id = Uuid::new_v4().to_string();
    let tmp = dir.join(format!("event-{id}.tmp"));
    let mut file = fs::File::create_new(&tmp)?;
    let result = (|| {
        file.write_all(id.as_bytes())?;
        file.sync_all()?;
        // Never overwrite a namespace already published by another manager.
        match fs::hard_link(&tmp, &path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        read()
    })();
    let _ = fs::remove_file(tmp);
    let namespace = result?;
    Ok(published_namespace(namespace, fs::File::open(dir).and_then(|d| d.sync_all())))
}

// A failed directory sync leaves durability uncertain, but the visible file
// is already authoritative for this process and any concurrent readers.
fn published_namespace(namespace: String, sync: std::io::Result<()>) -> String {
    if let Err(error) = sync {
        tracing::warn!("Event namespace published but directory sync failed: {error}");
    }
    namespace
}

pub fn observation(decoder: &str, receiver: &str, session: &str, record: &str) -> String {
    let node = NODE.get_or_init(|| Uuid::new_v4().to_string());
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
    fn identity_survives_config_repair_restart_and_long_backfill() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let dir = root.join("backups");
        let before = local_namespace(&dir).unwrap();
        let first = encode(&before, "auto_rx", "archive", "s", "1");
        for seq in 2..1200 {
            assert_ne!(first, encode(&before, "auto_rx", "archive", "s", &seq.to_string()));
        }
        std::fs::write(root.join("config.json"), "{}").unwrap();
        let recovered = local_namespace(&dir).unwrap();
        assert_eq!(first, encode(&recovered, "auto_rx", "archive", "s", "1"));
        let files = crate::backup::collect_config(&root);
        assert!(!files.iter().any(|(name, _)| name.contains("event-node-id")));
        assert_ne!(before, local_namespace(&root.join("other")).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sync_error_keeps_the_published_namespace() {
        let id = Uuid::new_v4().to_string();
        let failure = Err(std::io::Error::other("directory sync failed"));
        assert_eq!(published_namespace(id.clone(), failure), id);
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
