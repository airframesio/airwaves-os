//! Optimistic concurrency for dedicated receiver enrollment and MLAT.
use crate::{domain::AirwavesConfig, handlers::apps::recorded_app_ids, AppError};
use std::sync::LazyLock;

pub(crate) fn revision(
    config: &AirwavesConfig,
    id: &str,
    state: Option<&str>,
) -> Result<String, AppError> {
    static SALT: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());
    Ok(super::key(&[
        &SALT,
        &config.device.id,
        id,
        state.unwrap_or("missing"),
        &serde_json::to_string(&config.apps)?,
        &serde_json::to_string(&config.station)?,
    ]))
}

pub(crate) fn check(
    config: &AirwavesConfig,
    id: &str,
    state: Option<&str>,
    expected: &str,
    install: bool,
) -> Result<(), AppError> {
    let count = recorded_app_ids(config)
        .iter()
        .filter(|a| a.as_str() == id)
        .count();
    let valid = if install {
        count == 0 && state.is_none()
    } else {
        count == 1 && matches!(state, Some("created" | "exited" | "running"))
    };
    if !matches!(id, "plane-watch" | "airplanes-live")
        || !valid
        || revision(config, id, state)? != expected
    {
        return Err(AppError::BadRequest(
            "Receiver changed. Refresh Feeds and review it again.".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::tests::station;
    use serde_json::json;

    #[test]
    fn guard_enrollment_and_settings() {
        let mut c = station();
        let id = "plane-watch";
        c.apps = json!([]);
        let initial = revision(&c, id, None).unwrap();
        assert!(check(&c, id, None, &initial, true).is_ok());
        assert!(check(&c, id, Some("exited"), &initial, true).is_err());
        assert!(check(&c, "airplanes-live", None, &initial, true).is_err());
        c.apps = json!([{"id":id,"env":{"API_KEY":"secret"}}]);
        assert!(check(&c, id, None, &initial, true).is_err());
        let paused = Some("exited");
        let rev = revision(&c, id, paused).unwrap();
        assert!(check(&c, id, paused, &rev, false).is_ok());
        assert!(check(&c, id, Some("running"), &rev, false).is_err());
        c.station.altitude_m += 1;
        assert!(check(&c, id, paused, &rev, false).is_err());
        c.station.altitude_m -= 1;
        c.apps[0]["env"]["API_KEY"] = json!("other");
        assert!(check(&c, id, paused, &rev, false).is_err());
    }
}
