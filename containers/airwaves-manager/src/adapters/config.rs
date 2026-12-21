use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use tokio::fs;
use tokio::sync::{Mutex, MutexGuard};

use crate::domain::AirwavesConfig;
use crate::error::AppError;
use crate::ports::ConfigPort;

/// Reads and writes /etc/airwaves/config.json.
///
/// Every change is read-modify-write of the whole file, so two handlers
/// saving at once used to lose one of the changes. Writers now take one lock:
/// use [`ConfigAdapter::edit_config`] to change the config, which holds the
/// lock from the read until [`ConfigEdit::save`] (or until the edit is
/// dropped without saving). Don't start a second edit, or call
/// `write_config`, while holding one: the lock is not reentrant.
pub struct ConfigAdapter {
    path: PathBuf,
    lock: Mutex<()>,
}

/// A config read under the write lock. Derefs to the config; `save` writes it
/// and releases the lock, dropping it releases the lock without writing.
pub struct ConfigEdit<'a> {
    adapter: &'a ConfigAdapter,
    config: AirwavesConfig,
    _lock: MutexGuard<'a, ()>,
}

impl ConfigAdapter {
    pub fn new(path: &str) -> Self {
        Self {
            path: PathBuf::from(path),
            lock: Mutex::new(()),
        }
    }

    /// Read the config to change it. No other writer runs until the returned
    /// edit is saved or dropped.
    pub async fn edit_config(&self) -> Result<ConfigEdit<'_>, AppError> {
        let lock = self.lock.lock().await;
        let config = self.read_config().await?;
        Ok(ConfigEdit {
            adapter: self,
            config,
            _lock: lock,
        })
    }

    /// A complete replacement can repair a missing or malformed config.
    /// Hold the writer lock while resolving any references to previous values.
    pub async fn replace_config(
        &self,
        mut next: AirwavesConfig,
        merge: impl FnOnce(&mut AirwavesConfig, Option<&AirwavesConfig>) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        let _lock = self.lock.lock().await;
        let current = match fs::read(&self.path).await {
            Ok(bytes) => serde_json::from_slice(&bytes).ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        merge(&mut next, current.as_ref())?;
        self.store(&next).await
    }

    /// Write through a temporary file and rename it, so a crash or power
    /// cut mid-write never leaves a half-written config. Falls back to a
    /// plain write when the rename can't be done (file bind-mounted alone).
    async fn store(&self, config: &AirwavesConfig) -> Result<(), AppError> {
        let content = serde_json::to_string_pretty(config)?;
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        fs::write(&tmp, &content).await?;
        if let Ok(meta) = fs::metadata(&self.path).await {
            let _ = fs::set_permissions(&tmp, meta.permissions()).await;
        }
        if fs::rename(&tmp, &self.path).await.is_err() {
            let _ = fs::remove_file(&tmp).await;
            fs::write(&self.path, content).await?;
        }
        Ok(())
    }
}

impl ConfigEdit<'_> {
    /// Verify the complete candidate before the atomic commit. A single-file
    /// bind mount must fail closed here, without truncating the original.
    pub async fn save_verified_feeds(mut self, feeds: serde_json::Value) -> Result<(), AppError> {
        self.config.aggregators = feeds;
        self.save_verified().await
    }

    pub async fn save_verified(self) -> Result<(), AppError> {
        use tokio::io::AsyncWriteExt;
        let bytes = serde_json::to_vec_pretty(&self.config)?;
        let path = &self.adapter.path;
        let tmp = path.with_file_name(format!(".feeds-{}.tmp", uuid::Uuid::new_v4()));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(&tmp).await?;
        let result = async {
            file.write_all(&bytes).await?;
            file.sync_all().await?;
            if fs::read(&tmp).await? != bytes {
                return Err(AppError::Internal("Feed settings failed verification.".into()));
            }
            fs::set_permissions(&tmp, fs::metadata(path).await?.permissions()).await?;
            fs::rename(&tmp, path).await?;
            Ok(())
        }.await;
        if result.is_err() {
            let _ = fs::remove_file(tmp).await;
        }
        result
    }


    /// Write the changed config and release the lock. Returns the config as
    /// saved.
    pub async fn save(self) -> Result<AirwavesConfig, AppError> {
        self.adapter.store(&self.config).await?;
        Ok(self.config)
    }
}

impl Deref for ConfigEdit<'_> {
    type Target = AirwavesConfig;
    fn deref(&self) -> &AirwavesConfig {
        &self.config
    }
}

impl DerefMut for ConfigEdit<'_> {
    fn deref_mut(&mut self) -> &mut AirwavesConfig {
        &mut self.config
    }
}

impl ConfigPort for ConfigAdapter {
    async fn read_config(&self) -> Result<AirwavesConfig, AppError> {
        let content = fs::read_to_string(&self.path).await?;
        let config: AirwavesConfig = serde_json::from_str(&content)?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn base() -> AirwavesConfig {
        serde_json::from_value(serde_json::json!({
            "version": 1,
            "device": { "id": "d", "name": "n", "hostname": "h" },
            "station": { "latitude": 0.0, "longitude": 0.0, "altitude_m": 0, "operator": "" },
            "network": { "mode": "dhcp" },
            "services": { "gateway": { "enabled": true }, "manager": { "enabled": true } },
            "aggregators": {},
            "apps": [],
        }))
        .unwrap()
    }

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_config() -> (TempDir, Arc<ConfigAdapter>) {
        let dir = std::env::temp_dir().join(format!("aw-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, serde_json::to_string(&base()).unwrap()).unwrap();
        let adapter = Arc::new(ConfigAdapter::new(path.to_str().unwrap()));
        (TempDir(dir), adapter)
    }

    #[tokio::test]
    async fn full_replace_repairs_missing_or_malformed_config() {
        let (_dir, adapter) = temp_config();
        fs::remove_file(&adapter.path).await.unwrap();
        for bytes in [None, Some("{"), Some("{}")] {
            if let Some(raw) = bytes {
                fs::write(&adapter.path, raw).await.unwrap();
            }
            adapter.replace_config(base(), |_, previous| {
                assert!(previous.is_none());
                Ok(())
            }).await.unwrap();
            assert_eq!(adapter.read_config().await.unwrap().device.name, "n");
        }
    }

    #[tokio::test]
    async fn concurrent_edits_keep_every_change() {
        let (_dir, adapter) = temp_config();
        let mut tasks = Vec::new();
        for i in 0..20 {
            let a = adapter.clone();
            tasks.push(tokio::spawn(async move {
                let mut c = a.edit_config().await.unwrap();
                if !c.preferences.is_object() {
                    c.preferences = serde_json::json!({});
                }
                tokio::task::yield_now().await;
                c.preferences[format!("k{i}")] = serde_json::json!(i);
                c.save().await.unwrap();
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        let c = adapter.read_config().await.unwrap();
        let prefs = c.preferences.as_object().unwrap();
        assert_eq!(prefs.len(), 20);
    }

    #[tokio::test]
    async fn dropped_edit_writes_nothing_and_unlocks() {
        let (_dir, adapter) = temp_config();
        {
            let mut c = adapter.edit_config().await.unwrap();
            c.device.name = "never saved".into();
        }
        let c = adapter.edit_config().await.unwrap();
        assert_eq!(c.device.name, "n");
        c.save().await.unwrap();
    }
}
