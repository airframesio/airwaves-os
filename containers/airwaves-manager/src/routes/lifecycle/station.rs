//! Only edit the Airframes flag on one explicit serial + mode session.
//! A Docker restart rereads the directory-mounted station file.
use super::*;
use crate::{adapters::DockerAdapter, xng};
use std::path::{Path, PathBuf};
use tokio::fs;

pub(super) fn owns(row: &Route) -> bool {
    row.adapter == "native" && row.source_app.as_deref() == Some(xng::APP_ID)
}

fn stale() -> AppError {
    AppError::BadRequest(
        "Check the XNG version, receiver and sharing settings in My Apps, then preview again."
            .into(),
    )
}

fn matches_radio(row: &Route, radio: &str) -> bool {
    let source = format!("serial:{}", crate::sdr::serial_key(radio));
    row.sources.contains(&key(&[&row.node, &source]))
}

pub(super) fn edit(
    c: &AirwavesConfig,
    row: &Route,
    action: Action,
) -> Result<AirwavesConfig, AppError> {
    let mut next = c.clone();
    let mut records = next
        .apps
        .as_array_mut()
        .ok_or_else(stale)?
        .iter_mut()
        .filter(|a| a["id"] == xng::APP_ID);
    let app = records.next().ok_or_else(stale)?;
    if records.next().is_some() || action == Action::Remove {
        return Err(stale());
    }
    let env = recorded_app_env(c, xng::APP_ID);
    let mut radios = xng::sharing_records(&env)
        .into_iter()
        .filter(|(radio, mode)| mode == &row.data_class && matches_radio(row, radio));
    let (radio, mode) = radios.next().ok_or_else(stale)?;
    if radios.next().is_some() {
        return Err(stale());
    }
    let mut mask = value(&env, xng::PAUSED)
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect::<BTreeSet<_>>();
    let token = xng::session_token(&radio, &mode);
    if action == Action::Pause {
        mask.insert(token);
    } else {
        mask.remove(&token);
    }
    let fields = app["env"].as_object_mut().ok_or_else(stale)?;
    if mask.is_empty() {
        fields.remove(xng::PAUSED);
    } else {
        fields.insert(
            xng::PAUSED.into(),
            mask.into_iter().collect::<Vec<_>>().join(";").into(),
        );
    }
    validate(Some(c), &next)?;
    Ok(next)
}

fn patch(raw: &str, row: &Route) -> Result<String, AppError> {
    let mut doc: toml::Table = toml::from_str(raw).map_err(|_| stale())?;
    let account = doc
        .get("station-id")
        .and_then(|v| v.as_str())
        .ok_or_else(stale)?;
    let outputs = doc.get("outputs").ok_or_else(stale)?;
    let af = outputs.get("airframes").ok_or_else(stale)?;
    if !raw.starts_with("# Written by airwaves-manager from the xng app settings;")
        || row.account_ref != Some(key(&["airframes", account]))
        || af.get("enabled").and_then(|v| v.as_bool()) != Some(true)
        || af.get("station-id").is_some()
        || outputs.get("feed-airframes").and_then(|v| v.as_bool()) != Some(true)
    {
        return Err(stale());
    }
    let mut found = false;
    for session in doc
        .get_mut("session")
        .and_then(|v| v.as_array_mut())
        .ok_or_else(stale)?
    {
        if session.get("mode").and_then(|v| v.as_str()) != Some(row.data_class.as_str()) {
            continue;
        }
        let Some(serial) = session
            .get("sdr")
            .and_then(|v| v.as_str())
            .and_then(crate::sdr::serial_from_sdr_value)
        else {
            continue;
        };
        if !matches_radio(row, &serial) {
            continue;
        }
        if found || session.get("feed").and_then(|v| v.as_bool()) != Some(row.enabled) {
            return Err(stale());
        }
        session["feed"] = toml::Value::Boolean(!row.enabled);
        found = true;
    }
    if !found {
        return Err(stale());
    }
    encode(raw, &doc)
}

fn encode(raw: &str, doc: &toml::Table) -> Result<String, AppError> {
    let header = raw
        .lines()
        .take_while(|s| s.starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(format!(
        "{header}\n{}",
        toml::to_string(doc).map_err(|_| stale())?
    ))
}

// Recovery only turns sharing off. Never infer permission to start feeding.
fn enforce_pauses(raw: &str, mask: &str) -> Result<Option<String>, AppError> {
    if !raw.starts_with("# Written by airwaves-manager from the xng app settings;") {
        return Err(stale());
    }
    let mut doc: toml::Table = toml::from_str(raw).map_err(|_| stale())?;
    let mut changed = false;
    for session in doc
        .get_mut("session")
        .and_then(|v| v.as_array_mut())
        .ok_or_else(stale)?
    {
        let Some(serial) = session
            .get("sdr")
            .and_then(|v| v.as_str())
            .and_then(crate::sdr::serial_from_sdr_value)
        else {
            continue;
        };
        let mode = session
            .get("mode")
            .and_then(|v| v.as_str())
            .ok_or_else(stale)?;
        if xng::session_paused(mask, &serial, mode)
            && session.get("feed").and_then(|v| v.as_bool()) != Some(false)
        {
            session["feed"] = false.into();
            changed = true;
        }
    }
    changed.then(|| encode(raw, &doc)).transpose()
}

// The journal contains only the opaque route ID and a digest of the exact
// paused file. A different file means replacement never ran or was reverted.
async fn recover_pause(
    adapter: &crate::adapters::ConfigAdapter,
    path: &Path,
) -> Result<(), AppError> {
    let journal = path.with_extension("pause-intent");
    if !fs::try_exists(&journal).await? {
        return Ok(());
    }
    let intent = fs::read_to_string(&journal).await?;
    let raw = fs::read_to_string(path).await?;
    if let Some((id, digest)) = intent.split_once(':') {
        if key(&[&raw]) == digest {
            let mut config = adapter.edit_config().await?;
            if let Some(row) = inventory(&config)
                .into_iter()
                .find(|r| owns(r) && r.id == id)
            {
                fs::write(path.with_extension("pause-pending"), b"restart").await?;
                if row.enabled {
                    config.apps = edit(&config, &row, Action::Pause)?.apps;
                    config.save_verified().await?;
                }
            }
        }
    }
    fs::remove_file(journal).await?;
    Ok(())
}

pub(crate) async fn recover(state: &AppState) -> Result<(), AppError> {
    let _guard = EDIT.lock().await;
    recover_pause(&state.config, &path()).await?;
    let config = state.config.read_config().await?;
    let env = recorded_app_env(&config, xng::APP_ID);
    let mask = value(&env, xng::PAUSED);
    if mask.is_empty() {
        return Ok(());
    }
    let path = path();
    let raw = fs::read_to_string(&path).await?;
    let pending = path.with_extension("pause-pending");
    if let Some(next) = enforce_pauses(&raw, mask)? {
        fs::write(&pending, b"restart").await?;
        replace(&path, &raw, &next).await?;
    }
    if fs::try_exists(&pending).await? {
        let clients = timeout(Duration::from_secs(4), state.docker.list_containers())
            .await
            .map_err(|_| stale())??;
        if let Some(c) = clients.iter().find(|c| c.name == "airwaves-xng") {
            if c.state == "running" {
                let (id, _) = inspect(&state.docker).await?;
                timeout(Duration::from_secs(20), state.docker.restart_container(&id))
                    .await
                    .map_err(|_| stale())??;
            } else if !matches!(c.state.as_str(), "created" | "exited") {
                return Err(stale());
            }
        }
        fs::remove_file(pending).await?;
    }
    Ok(())
}

fn path() -> PathBuf {
    xng::apps_dir().join(xng::APP_ID).join("station.toml")
}

async fn inspect(docker: &DockerAdapter) -> Result<(String, String), AppError> {
    let info = timeout(
        Duration::from_secs(3),
        docker.inspect_sender("airwaves-xng"),
    )
    .await
    .map_err(|_| stale())??;
    let cfg = info.config.ok_or_else(stale)?;
    let labels = cfg.labels.ok_or_else(stale)?;
    let image = cfg
        .image
        .as_deref()
        .unwrap_or_default()
        .split('@')
        .next()
        .unwrap_or_default();
    let tag = image
        .strip_prefix("ghcr.io/airframesio/xng:")
        .ok_or_else(stale)?;
    let version = tag
        .trim_start_matches('v')
        .split('.')
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| stale())?;
    let state = info.state.ok_or_else(stale)?;
    let dir = xng::host_apps_dir().join(xng::APP_ID);
    if version.len() != 3
        || version.as_slice() < &[0, 43, 2][..]
        || value(&labels, "managed-by") != "airwaves"
        || value(&labels, "airwaves-app-id") != "xng"
        || cfg.cmd.unwrap_or_default() != ["station", "/etc/xng/station.toml"]
        || state.status.map(|s| s.to_string()).as_deref() != Some("running")
        || !info.mounts.unwrap_or_default().iter().any(|m| {
            m.destination.as_deref() == Some("/etc/xng") && m.source.as_deref() == dir.to_str()
        })
    {
        return Err(stale());
    }
    Ok((
        info.id.ok_or_else(stale)?,
        state.started_at.ok_or_else(stale)?,
    ))
}

pub(super) struct Change {
    pause: Option<String>,
    old: String,
    new: String,
    id: String,
    started: String,
}

pub(super) async fn prepare(docker: &DockerAdapter, p: &mut Plan) -> Result<Change, AppError> {
    let (id, started) = inspect(docker).await?;
    let old = fs::read_to_string(path()).await?;
    let new = patch(&old, &p.current.route)?;
    p.revision = p
        .revision
        .as_ref()
        .map(|rev| key(&[rev, &id, &started, &old]));
    p.current.container_state = Some("running".into());
    Ok(Change {
        pause: (p.action == Action::Pause).then(|| p.current.route.id.clone()),
        old,
        new,
        id,
        started,
    })
}

async fn replace(path: &Path, expected: &str, next: &str) -> Result<(), AppError> {
    use tokio::io::AsyncWriteExt;
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(&tmp).await?;
    let result = async {
        file.write_all(next.as_bytes()).await?;
        file.sync_all().await?;
        fs::set_permissions(&tmp, fs::metadata(path).await?.permissions()).await?;
        if fs::read_to_string(path).await? != expected {
            return Err(stale());
        }
        fs::rename(&tmp, path).await?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(tmp).await;
    }
    result
}

pub(super) async fn apply(
    docker: &DockerAdapter,
    change: Change,
    save: impl std::future::Future<Output = Result<(), AppError>>,
) -> Result<(), AppError> {
    let path = path();
    let journal = path.with_extension("pause-intent");
    let pending = path.with_extension("pause-pending");
    if let Some(id) = &change.pause {
        use tokio::io::AsyncWriteExt;
        let mut file = fs::File::create(&journal).await?;
        file.write_all(format!("{id}:{}", key(&[&change.new])).as_bytes())
            .await?;
        file.sync_all().await?;
    }
    fs::write(&pending, b"restart").await?;
    replace(&path, &change.old, &change.new).await?;
    let result = async {
        timeout(
            Duration::from_secs(20),
            docker.restart_container(&change.id),
        )
        .await
        .map_err(|_| stale())??;
        for delay in [200, 500, 1000] {
            sleep(Duration::from_millis(delay)).await;
            if inspect(docker)
                .await
                .is_ok_and(|(id, time)| id == change.id && time != change.started)
                && fs::read_to_string(&path).await? == change.new
            {
                return save.await;
            }
        }
        Err(stale())
    }
    .await;
    if result.is_err() {
        replace(&path, &change.new, &change.old).await?;
        timeout(
            Duration::from_secs(20),
            docker.restart_container(&change.id),
        )
        .await
        .map_err(|_| stale())??;
    }
    if change.pause.is_some() {
        let _ = fs::remove_file(journal).await;
    }
    let _ = fs::remove_file(pending).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::tests::{feed, station};
    use serde_json::json;

    fn fixture() -> (AirwavesConfig, String, String) {
        let mut c = station();
        c.apps = json!([{"id":"xng","env":{"XNG_MODES":"A=acars+vdl2,B=acars","XNG_STATION_ID":"TEST","XNG_FEED_AIRFRAMES":"true"}}]);
        let id = inventory(&c)
            .into_iter()
            .find(|r| r.data_class == "acars" && matches_radio(r, "A"))
            .unwrap()
            .id;
        let sessions =
            [("A", "acars"), ("A", "vdl2"), ("B", "acars")].map(|(radio, mode)| xng::Session {
                sdr: format!("driver=rtlsdr,serial={radio}"),
                mode: mode.into(),
                ..Default::default()
            });
        let raw = xng::render_station("TEST", true, None, &sessions, &Default::default());
        (c, id, raw)
    }

    #[test]
    fn round_trip_changes_only_one_session() {
        let (c, id, raw) = fixture();
        let (preview, next) = plan(&c, &id, Action::Pause).unwrap();
        assert_eq!(preview.current.same_owner.len(), 2);
        let muted = patch(&raw, &preview.current.route).unwrap();
        let mut expected: toml::Table = toml::from_str(&raw).unwrap();
        expected["session"][0]["feed"] = false.into();
        assert_eq!(toml::from_str::<toml::Table>(&muted).unwrap(), expected);
        let loaded: AirwavesConfig =
            serde_json::from_slice(&serde_json::to_vec(&next.unwrap()).unwrap()).unwrap();
        assert!(plan(&loaded, &id, Action::Pause).unwrap().1.is_none());
        let (resume, restored) = plan(&loaded, &id, Action::Resume).unwrap();
        assert_eq!(restored.unwrap().apps, c.apps);
        let unmuted = patch(&muted, &resume.current.route).unwrap();
        assert_eq!(
            toml::from_str::<toml::Table>(&unmuted).unwrap(),
            toml::from_str::<toml::Table>(&raw).unwrap()
        );
        assert!(patch(&muted, &preview.current.route).is_err());
        assert!(patch(&raw.replace("serial=B", "serial=A"), &preview.current.route).is_err());
        assert!(patch(&raw.replace("TEST", "OTHER"), &preview.current.route).is_err());
        assert!(patch(&raw.replace("serial=A", "serial=C"), &preview.current.route).is_err());
        assert!(plan(&c, &id, Action::Remove).unwrap().0.revision.is_none());
    }

    #[test]
    fn interrupted_resume_is_repaired_without_reactivating_other_sessions() {
        let (c, id, raw) = fixture();
        let paused = plan(&c, &id, Action::Pause).unwrap().1.unwrap();
        let mask = format!(" other ; {} ; ", xng::session_token("a", "acars"));
        let repaired = enforce_pauses(&raw, &mask).unwrap().unwrap();
        let target = detail(&c, &id).unwrap().route;
        assert_eq!(repaired, patch(&raw, &target).unwrap());
        assert!(enforce_pauses(&repaired, &mask).unwrap().is_none());
        assert!(enforce_pauses(&repaired, "other").unwrap().is_none());
        let mut spaced = paused;
        spaced.apps[0]["env"][xng::PAUSED] = mask.into();
        let restored = plan(&spaced, &id, Action::Resume).unwrap().1.unwrap();
        assert_eq!(restored.apps[0]["env"][xng::PAUSED], "other");
    }

    #[test]
    fn resume_respects_consent_and_new_routes() {
        let (c, _, _) = fixture();
        let id = inventory(&c)
            .into_iter()
            .find(|r| r.data_class == "vdl2")
            .unwrap()
            .id;
        let mut paused = plan(&c, &id, Action::Pause).unwrap().1.unwrap();
        let mut other = feed("other", "xng", "feed.airframes.io");
        other["protocol"] = "udp".into();
        other["port"] = 5552.into();
        paused.aggregators = json!({"other":other});
        assert!(plan(&paused, &id, Action::Resume).is_err());
        paused.apps[0]["env"]["XNG_FEED_AIRFRAMES"] = "false".into();
        assert!(plan(&paused, &id, Action::Resume).is_err());
    }

    #[tokio::test]
    async fn interrupted_pause_reconciles_only_after_replacement() {
        let dir = std::env::temp_dir().join(format!("aw-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).await.unwrap();
        let path = dir.join("station.toml");
        let cfg = dir.join("config.json");
        let (c, id, raw) = fixture();
        let adapter = crate::adapters::ConfigAdapter::new(cfg.to_str().unwrap());
        fs::write(&cfg, serde_json::to_vec(&c).unwrap())
            .await
            .unwrap();
        let muted = patch(&raw, &detail(&c, &id).unwrap().route).unwrap();
        let intent = format!("{id}:{}", key(&[&muted]));
        for (data, enabled) in [(&raw, true), (&muted, false), (&muted, false)] {
            fs::write(&path, data).await.unwrap();
            fs::write(path.with_extension("pause-intent"), &intent)
                .await
                .unwrap();
            recover_pause(&adapter, &path).await.unwrap();
            let config = adapter.read_config().await.unwrap();
            assert_eq!(detail(&config, &id).unwrap().route.enabled, enabled);
            assert_eq!(
                fs::try_exists(path.with_extension("pause-pending"))
                    .await
                    .unwrap(),
                !enabled
            );
            assert!(!fs::try_exists(path.with_extension("pause-intent"))
                .await
                .unwrap());
        }
        fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn station_write_checks_current_contents_and_can_revert() {
        let path = std::env::temp_dir().join(format!("aw-{}.toml", uuid::Uuid::new_v4()));
        fs::write(&path, "old").await.unwrap();
        assert!(replace(&path, "stale", "next").await.is_err());
        replace(&path, "old", "next").await.unwrap();
        replace(&path, "next", "old").await.unwrap();
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "old");
        fs::remove_file(path).await.unwrap();
    }
}
