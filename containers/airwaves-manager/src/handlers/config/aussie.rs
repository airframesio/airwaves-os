//! AussieADSB's receiver ID also authorizes changes to the registration.
//! It appears in two compound settings, alongside unrelated public IDs.
use std::collections::HashMap;

use serde_json::{Map, Value};

use super::REDACTED;
use crate::adsb_networks::{
    feeder_ids, format_ids, valid_feeder_id, IDS_KEY, PORTS_KEY, RELAY_APP,
};
use crate::aussieadsb::NETWORK;
use crate::AppError;

const CONFIG: &str = "ULTRAFEEDER_CONFIG";
type Env = HashMap<String, String>;

fn connectors(config: &str) -> impl Iterator<Item = &str> {
    config.split(';').filter(|row| {
        row.split(',').nth(1).is_some_and(|host| {
            host.trim()
                .trim_end_matches('.')
                .eq_ignore_ascii_case("aussieadsb.com")
        })
    })
}

pub(super) fn hide(env: &mut Map<String, Value>) {
    if let Some(raw) = env.get(IDS_KEY).and_then(Value::as_str) {
        let mut ids = feeder_ids(raw);
        if let Some(key) = ids.get_mut(NETWORK) {
            *key = REDACTED.to_string();
            env.insert(IDS_KEY.into(), Value::String(format_ids(&ids)));
        }
    }
    // Generated connector records contain the same secret as both name and
    // uuid. Also cover a manually configured Ultrafeeder.
    if env
        .get(CONFIG)
        .and_then(Value::as_str)
        .is_some_and(|s| connectors(s).next().is_some())
    {
        env.insert(CONFIG.into(), Value::String(REDACTED.to_string()));
    }
}

pub(super) fn log_keys(env: &Map<String, Value>, values: &mut Vec<String>) {
    if let Some(raw) = env.get(IDS_KEY).and_then(Value::as_str) {
        if let Some(key) = feeder_ids(raw).remove(NETWORK) {
            values.push(key);
        }
    }
    if let Some(config) = env.get(CONFIG).and_then(Value::as_str) {
        for record in connectors(config) {
            for option in record.split(',').skip(3) {
                if let Some((name, key)) = option.split_once('=') {
                    if matches!(name.trim(), "uuid" | "name") && !key.trim().is_empty() {
                        values.push(key.trim().to_string());
                    }
                }
            }
        }
    }
}

/// Called before combining a settings edit with the saved app. A masked
/// credential can only be used on the port assigned to that same station.
pub(crate) fn restore(app: &str, edit: &mut Env, saved: &Env) -> Result<(), AppError> {
    if app == RELAY_APP && edit.get(CONFIG).is_some_and(|v| v == REDACTED) {
        // A relay's connectors are derived from the newly selected networks.
        // They may be absent in the current app when the station is paused.
        edit.remove(CONFIG);
    } else if edit.get(CONFIG).is_some_and(|v| v == REDACTED) {
        let cfg = saved
            .get(CONFIG)
            .filter(|v| connectors(v).next().is_some())
            .ok_or_else(|| {
                AppError::BadRequest("Re-enter the AussieADSB connector settings.".into())
            })?;
        edit.insert(CONFIG.into(), cfg.clone());
    }
    if app != RELAY_APP || !(edit.contains_key(IDS_KEY) || edit.contains_key(PORTS_KEY)) {
        return Ok(());
    }
    let pairs = |env: &Env, key: &str| env.get(key).map(|s| feeder_ids(s)).unwrap_or_default();
    let mut ids = pairs(edit, IDS_KEY);
    let mut ports = pairs(edit, PORTS_KEY);
    let old_id = pairs(saved, IDS_KEY).remove(NETWORK);
    let missing = || AppError::BadRequest("Look up the AussieADSB station key again.".into());
    if let Some(key) = ids.get(NETWORK).filter(|v| *v != REDACTED) {
        // Replacing a registration needs its new port in the same edit.
        if old_id.as_ref() != Some(key) {
            if !valid_feeder_id(key)
                || !ports
                    .get(NETWORK)
                    .is_some_and(|v| v.parse::<u16>().is_ok_and(|p| p > 0))
            {
                return Err(missing());
            }
            return Ok(());
        }
    }
    let Some(key) = old_id.filter(|k| valid_feeder_id(k)) else {
        if ids.contains_key(NETWORK) {
            return Err(missing());
        }
        return Ok(());
    };
    let old_port = pairs(saved, PORTS_KEY)
        .remove(NETWORK)
        .ok_or_else(missing)?;
    if ports.get(NETWORK).is_some_and(|v| v != &old_port) {
        return Err(missing());
    }
    // Older settings dialogs may omit an off network. Keep the pair until
    // the owner replaces it. The selection alone controls where data goes.
    if edit.contains_key(IDS_KEY) {
        ids.insert(NETWORK.into(), key);
        edit.insert(IDS_KEY.into(), format_ids(&ids));
    }
    ports.insert(NETWORK.into(), old_port);
    edit.insert(PORTS_KEY.into(), format_ids(&ports));
    Ok(())
}

/// Full config and backup round trips resolve against the same app ID,
/// never a neighbor in the array or another device.
pub(super) fn restore_apps(apps: &mut Value, current: &Value) -> Result<(), AppError> {
    for app in apps.as_array_mut().into_iter().flatten() {
        let Some(id) = app.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        let Some(env) = app.get_mut("env").filter(|e| e.is_object()) else {
            continue;
        };
        if id != RELAY_APP && env[CONFIG] != REDACTED {
            continue;
        }
        let prior = current
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == id))
            .and_then(|row| row.get("env"))
            .and_then(|e| serde_json::from_value(e.clone()).ok())
            .unwrap_or_default();
        let mut edit = serde_json::from_value(env.clone())?;
        restore(&id, &mut edit, &prior)?;
        if id == RELAY_APP {
            // A restored selection may differ from today's. Derive the
            // connectors again rather than resurrecting a disabled feed.
            let plan = crate::adsb_networks::relay_plan(&edit);
            if plan.ids.contains_key(NETWORK) {
                edit.insert(CONFIG.into(), crate::adsb_networks::relay_config(&plan));
            }
        }
        *env = serde_json::to_value(edit)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{redact_secrets, restore_redacted, LogFilter};
    use super::*;
    use crate::adsb_networks::{relay_config, relay_plan, MLAT_KEY, NETWORKS_KEY};
    use crate::domain::AirwavesConfig;
    use serde_json::json;

    const KEY: &str = "d8f44a80-2ad6-4650-9d2a-b98bd59ae123";

    fn settings() -> Env {
        let mut env = Env::from([
            (
                IDS_KEY.into(),
                format!("adsb-fi=public-id;aussieadsb={KEY}"),
            ),
            (PORTS_KEY.into(), "aussieadsb=41234".into()),
            (NETWORKS_KEY.into(), "adsb-fi,aussieadsb".into()),
            (MLAT_KEY.into(), "aussieadsb".into()),
        ]);
        env.insert(CONFIG.into(), relay_config(&relay_plan(&env)));
        env
    }

    #[test]
    fn config_and_export_hide_both_copies_and_restore_to_the_right_app() {
        let saved = json!({"apps":[
            {"id": RELAY_APP, "env": settings()},
            {"id": "readsb", "env":{"BEASTPORT":"30005"}}
        ]});
        let mut view = saved.clone();
        redact_secrets(&mut view);
        assert!(!view.to_string().contains(KEY));
        let env = &view["apps"][0]["env"];
        assert_eq!(env[IDS_KEY], "adsb-fi=public-id;aussieadsb=__REDACTED__");
        assert_eq!(env[CONFIG], REDACTED);
        assert_eq!(env[PORTS_KEY], "aussieadsb=41234");
        view["apps"].as_array_mut().unwrap().reverse();
        restore_redacted(&mut view, &saved);
        restore_apps(&mut view["apps"], &saved["apps"]).unwrap();
        assert_eq!(view["apps"][1], saved["apps"][0]);
        assert_eq!(view["apps"][0], saved["apps"][1]);
    }

    #[test]
    fn restoring_a_backup_rebuilds_only_the_selected_connectors() {
        let active = json!([{"id": RELAY_APP, "env": settings()}]);
        let mut off = active.clone();
        off[0]["env"][NETWORKS_KEY] = json!("adsb-fi");
        off[0]["env"][MLAT_KEY] = json!("");
        let env = serde_json::from_value(off[0]["env"].clone()).unwrap();
        off[0]["env"][CONFIG] = json!(relay_config(&relay_plan(&env)));
        for (backup, current) in [(&active, &off), (&off, &active)] {
            let mut restored = backup.clone();
            redact_secrets(&mut restored);
            restore_apps(&mut restored, current).unwrap();
            assert_eq!(restored, *backup);
        }
    }

    #[test]
    fn saved_key_survives_changes_without_leaving_feeding_enabled() {
        let saved = settings();
        let mut edit = Env::from([
            (NETWORKS_KEY.into(), "adsb-fi".into()),
            (
                IDS_KEY.into(),
                "adsb-fi=new-public-id;aussieadsb=__REDACTED__".into(),
            ),
            (PORTS_KEY.into(), "aussieadsb=41234".into()),
        ]);
        restore(RELAY_APP, &mut edit, &saved).unwrap();
        let mut app = crate::domain::CatalogApp {
            id: RELAY_APP.into(),
            env: edit.clone(),
            ..Default::default()
        };
        crate::adsb_networks::prepare(&mut app).unwrap();
        let disabled = relay_plan(&app.env);
        assert!(!app.env[CONFIG].contains(KEY));
        assert_eq!(disabled.ids[NETWORK], KEY);
        assert_eq!(disabled.ports[NETWORK], 41234);
        assert_eq!(disabled.ids["adsb-fi"], "new-public-id");
        assert!(!relay_config(&disabled).contains(KEY));
        let mut next = Env::from([
            (NETWORKS_KEY.into(), "aussieadsb".into()),
            (IDS_KEY.into(), "adsb-fi=new-public-id".into()),
        ]);
        restore(RELAY_APP, &mut next, &edit).unwrap();
        assert!(relay_config(&relay_plan(&next))
            .contains(&format!("41234,beast_reduce_plus_out,uuid={KEY}")));
    }

    #[test]
    fn missing_or_mismatched_credentials_cannot_retarget_a_station() {
        let mut edit = Env::from([
            (IDS_KEY.into(), "aussieadsb=__REDACTED__".into()),
            (PORTS_KEY.into(), "aussieadsb=12345".into()),
        ]);
        assert!(restore(RELAY_APP, &mut edit, &Env::new()).is_err());
        assert!(restore(RELAY_APP, &mut edit, &settings()).is_err());
        edit.insert(IDS_KEY.into(), "aussieadsb=replacement-id".into());
        edit.remove(PORTS_KEY);
        assert!(restore(RELAY_APP, &mut edit, &settings()).is_err());
        edit.insert(PORTS_KEY.into(), "aussieadsb=12234".into());
        restore(RELAY_APP, &mut edit, &settings()).unwrap();
        assert_eq!(edit[IDS_KEY], "aussieadsb=replacement-id");
        assert!(!edit.values().any(|v| v.contains(KEY)));
    }

    #[test]
    fn logs_filter_the_station_token_by_itself_even_when_disabled() {
        let mut env = settings();
        env.remove(CONFIG);
        env.insert(NETWORKS_KEY.into(), "adsb-fi".into());
        let config: AirwavesConfig = serde_json::from_value(json!({
            "version":1, "device":{"id":"n","name":"s","hostname":"h"},
            "station":{"latitude":0.0,"longitude":0.0,"altitude_m":0,"operator":""},
            "network":{"mode":"dhcp"},
            "services":{"gateway":{"enabled":true},"manager":{"enabled":true}},
            "apps":[{"id":RELAY_APP,"env":env}], "aggregators":{}
        }))
        .unwrap();
        let filter = LogFilter::new(&config);
        // A connector printed before a key rotation can outlive the old setting.
        assert_eq!(
            filter.filter("mlat,aussieadsb.com,30000,name=prior-id"),
            REDACTED
        );
        assert_eq!(
            filter.filter("AIRWAVES_FEEDER_IDS=aussieadsb=prior-id"),
            REDACTED
        );
        assert_eq!(
            filter.filter(&format!("healthy\nMLAT user {KEY}\nonly-id: public-id")),
            "healthy\n__REDACTED__\nonly-id: public-id"
        );
    }

    #[test]
    fn raw_ultrafeeder_credentials_are_private_without_hiding_other_setups() {
        let mut env = json!({CONFIG:format!("mlat,AussieADSB.com.,30000,name={KEY},uuid={KEY}")});
        let mut values = vec![];
        log_keys(env.as_object().unwrap(), &mut values);
        assert!(values.iter().any(|v| v == KEY));
        redact_secrets(&mut env);
        assert_eq!(env[CONFIG], REDACTED);
        let mut plain = json!({CONFIG:"adsb,feed.adsb.fi,30004,beast_reduce_plus_out"});
        let before = plain.clone();
        redact_secrets(&mut plain);
        assert_eq!(plain, before);
    }
}
