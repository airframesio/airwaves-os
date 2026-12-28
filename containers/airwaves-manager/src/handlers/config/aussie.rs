//! AussieADSB's receiver ID also authorizes changes to the registration.
//! Older settings packed it alongside public IDs. Keep this migration and
//! the assigned port check at the boundary where app settings are merged.
use std::collections::HashMap;

use serde_json::{Map, Value};

use super::REDACTED;
use crate::adsb_networks::{
    feeder_ids, format_ids, valid_feeder_id, IDS_KEY, PORTS_KEY, RELAY_APP,
};
use crate::aussieadsb::NETWORK;
use crate::AppError;

const CONFIG: &str = "ULTRAFEEDER_CONFIG";
const SECRET: &str = "AUSSIEADSB_KEY";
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

/// Normalize an older config before the standard secret filters run.
pub(super) fn migrate_view(env: &mut Map<String, Value>) {
    if let Some(raw) = env.get(IDS_KEY).and_then(Value::as_str) {
        let mut ids = feeder_ids(raw);
        if let Some(key) = ids.remove(NETWORK) {
            env.entry(SECRET).or_insert(Value::String(key));
            env.insert(IDS_KEY.into(), Value::String(format_ids(&ids)));
        }
    }
}

pub(super) fn log_keys(env: &Map<String, Value>, values: &mut Vec<String>) {
    if let Some(raw) = env.get(IDS_KEY).and_then(Value::as_str) {
        if let Some(key) = feeder_ids(raw).remove(NETWORK) {
            values.push(key);
        }
    }
    connector_keys(env, values);
}

/// Cover manually entered Ultrafeeder rows and legacy station keys below
/// the normal length threshold for embedded secret matching.
pub(super) fn connector_keys(env: &Map<String, Value>, values: &mut Vec<String>) {
    if let Some(config) = env.get(CONFIG).and_then(Value::as_str) {
        for record in connectors(config) {
            for option in record.split(',').skip(3) {
                if let Some((name, key)) = option.split_once('=') {
                    if matches!(name.trim(), "uuid" | "name") && valid_feeder_id(key.trim()) {
                        values.push(key.trim().to_string());
                    }
                }
            }
        }
    }
}

/// Resolve a masked registration only against the same app's saved key.
/// A changed key must carry its own port in the same request.
pub(crate) fn restore(app: &str, edit: &mut Env, saved: &Env) -> Result<(), AppError> {
    if app != RELAY_APP {
        // A raw Ultrafeeder connector may also contain a registration key.
        if let Some(config) = edit.get(CONFIG).filter(|v| v.contains(REDACTED)) {
            let mut view = serde_json::to_value(saved)?;
            super::redact_secrets(&mut view);
            if view[CONFIG].as_str() != Some(config.as_str()) {
                return Err(AppError::BadRequest(
                    "Re-enter the modified Ultrafeeder connector settings.".into(),
                ));
            }
            edit.insert(CONFIG.into(), saved[CONFIG].clone());
        }
        return Ok(());
    }
    // A padded marker (" __REDACTED__ ") is the marker: every check below
    // must read the request the same way.
    if let Some(v) = edit.get_mut(SECRET) {
        if v.trim().len() != v.len() {
            *v = v.trim().to_owned();
        }
    }
    if let Some(raw) = edit.get(IDS_KEY) {
        let mut ids = feeder_ids(raw);
        if let Some(key) = ids.remove(NETWORK) {
            if edit.get(SECRET).is_none_or(|v| v == REDACTED) {
                edit.insert(SECRET.into(), key);
            }
            edit.insert(IDS_KEY.into(), format_ids(&ids));
        }
    }
    // A dedicated key replacement without an IDs edit must supersede
    // any packed copy still on disk from an older manager.
    if !edit.contains_key(IDS_KEY) && edit.contains_key(SECRET) {
        if let Some(raw) = saved.get(IDS_KEY) {
            let mut ids = feeder_ids(raw);
            if ids.remove(NETWORK).is_some() {
                edit.insert(IDS_KEY.into(), format_ids(&ids));
            }
        }
    }
    let prior = crate::adsb_networks::relay_plan(saved);
    let old_key = prior.ids.get(NETWORK).filter(|v| valid_feeder_id(v));
    let missing = || AppError::BadRequest("Look up the AussieADSB station key again.".into());
    let key = match edit.get(SECRET).map(|s| s.trim()) {
        Some(REDACTED) => old_key.ok_or_else(missing)?.clone(),
        None => match old_key {
            Some(k) => k.clone(),
            None => return Ok(()),
        },
        Some(k) => k.to_owned(),
    };
    let mut ports = edit
        .get(PORTS_KEY)
        .map(|s| feeder_ids(s))
        .unwrap_or_default();
    let requested = ports
        .get(NETWORK)
        .map(|v| v.parse::<u16>())
        .transpose()
        .map_err(|_| missing())?;
    let port = if key.is_empty() {
        // Clearing a key must remove the old port too. An enabled network
        // without credentials will also be refused by prepare_relay.
        if requested.is_some()
            || crate::adsb_networks::relay_plan(edit)
                .networks
                .iter()
                .any(|id| id == NETWORK)
        {
            return Err(missing());
        }
        None
    } else if old_key == Some(&key)
        && (requested.is_none() || edit.get(SECRET).is_none_or(|v| v == REDACTED))
    {
        // A fresh lookup may repair a lost or reassigned port, but only
        // when the caller supplies the real credential again.
        match (prior.ports.get(NETWORK).copied(), requested) {
            (Some(saved), Some(p)) if p != saved => return Err(missing()),
            (Some(saved), _) => Some(saved),
            (None, Some(_)) => return Err(missing()),
            // A station that isn't fed keeps its key without a port, as
            // prepare_relay allows; turning it on again asks for the port.
            (None, None) if !crate::adsb_networks::relay_plan(edit).networks.iter().any(|id| id == NETWORK) => None,
            (None, None) => return Err(missing()),
        }
    } else {
        if !valid_feeder_id(&key) {
            return Err(missing());
        }
        Some(requested.filter(|p| *p > 0).ok_or_else(missing)?)
    };
    if let Some(port) = port {
        ports.insert(NETWORK.into(), port.to_string());
    }
    edit.insert(SECRET.into(), key);
    edit.insert(PORTS_KEY.into(), format_ids(&ports));
    // The relay builds these from the selected networks. Never copy a
    // stale or edited connector containing a placeholder into the app.
    edit.remove(CONFIG);
    Ok(())
}

/// Full config and backup round trips resolve against the same app ID.
pub(super) fn restore_apps(apps: &mut Value, current: &Value) -> Result<(), AppError> {
    for app in apps.as_array_mut().into_iter().flatten() {
        if app["id"] != RELAY_APP {
            continue;
        }
        let Some(env) = app.get_mut("env").filter(|e| e.is_object()) else {
            continue;
        };
        let prior = current
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == RELAY_APP))
            .and_then(|row| row.get("env"))
            .and_then(|e| serde_json::from_value(e.clone()).ok())
            .unwrap_or_default();
        let mut edit = serde_json::from_value(env.clone())?;
        restore(RELAY_APP, &mut edit, &prior)?;
        if edit.contains_key(SECRET) {
            let plan = crate::adsb_networks::relay_plan(&edit);
            edit.insert(CONFIG.into(), crate::adsb_networks::relay_config(&plan));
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
            (IDS_KEY.into(), "adsb-fi=public-id".into()),
            (SECRET.into(), KEY.into()),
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
        assert_eq!(env[IDS_KEY], "adsb-fi=public-id");
        assert_eq!(env[SECRET], REDACTED);
        assert!(env[CONFIG].as_str().unwrap().contains("uuid=__REDACTED__"));
        assert_eq!(env[PORTS_KEY], "aussieadsb=41234");
        view["apps"].as_array_mut().unwrap().reverse();
        restore_apps(&mut view["apps"], &saved["apps"]).unwrap();
        restore_redacted(&mut view, &saved);
        assert_eq!(view["apps"][1], saved["apps"][0]);
        assert_eq!(view["apps"][0], saved["apps"][1]);
    }

    #[test]
    fn older_packed_ids_migrate_to_a_private_setting_even_for_short_tokens() {
        let mut legacy = settings();
        legacy.remove(SECRET);
        legacy.insert(
            IDS_KEY.into(),
            "adsb-fi=public-id;aussieadsb=oldkey99".into(),
        );
        legacy.insert(CONFIG.into(), relay_config(&relay_plan(&legacy)));
        let stored = json!([{"id":RELAY_APP, "env":legacy}]);
        let mut view = stored.clone();
        redact_secrets(&mut view);
        assert!(!view.to_string().contains("oldkey99"));
        assert_eq!(view[0]["env"][SECRET], REDACTED);
        assert_eq!(view[0]["env"][IDS_KEY], "adsb-fi=public-id");
        restore_apps(&mut view, &stored).unwrap();
        restore_redacted(&mut view, &stored);
        assert_eq!(view[0]["env"][SECRET], "oldkey99");
        assert_eq!(view[0]["env"][IDS_KEY], "adsb-fi=public-id");
        assert_eq!(view[0]["env"][CONFIG], stored[0]["env"][CONFIG]);
    }

    #[test]
    fn repairing_the_assigned_port_needs_the_original_key() {
        let mut saved = settings();
        saved.remove(PORTS_KEY);
        let mut edit = Env::from([
            (SECRET.into(), REDACTED.into()),
            (PORTS_KEY.into(), "aussieadsb=34567".into()),
        ]);
        assert!(restore(RELAY_APP, &mut edit, &saved).is_err());
        edit.insert(SECRET.into(), KEY.into());
        restore(RELAY_APP, &mut edit, &saved).unwrap();
        assert_eq!(edit[PORTS_KEY], "aussieadsb=34567");
    }

    #[test]
    fn legacy_and_dedicated_key_replacements_keep_the_right_port() {
        let mut saved = settings();
        let mut legacy = Env::from([
            (SECRET.into(), REDACTED.into()),
            (
                IDS_KEY.into(),
                "adsb-fi=public-id;aussieadsb=replacement-id".into(),
            ),
        ]);
        assert!(restore(RELAY_APP, &mut legacy.clone(), &saved).is_err());
        legacy.insert(PORTS_KEY.into(), "aussieadsb=32123".into());
        restore(RELAY_APP, &mut legacy, &saved).unwrap();
        assert_eq!(legacy[SECRET], "replacement-id");
        assert_eq!(legacy[IDS_KEY], "adsb-fi=public-id");
        assert_eq!(legacy[PORTS_KEY], "aussieadsb=32123");

        // A new private setting must supersede a packed legacy key even
        // when no public IDs were included in the partial settings edit.
        saved.remove(SECRET);
        saved.insert(
            IDS_KEY.into(),
            format!("adsb-fi=public-id;aussieadsb={KEY}"),
        );
        let mut private = Env::from([
            (SECRET.into(), "replacement-id".into()),
            (PORTS_KEY.into(), "aussieadsb=32123".into()),
        ]);
        restore(RELAY_APP, &mut private, &saved).unwrap();
        saved.extend(private);
        let plan = relay_plan(&saved);
        assert_eq!(plan.ids[NETWORK], "replacement-id");
        assert_eq!(plan.ids["adsb-fi"], "public-id");
        assert_eq!(plan.ports[NETWORK], 32123);
        assert!(!relay_config(&plan).contains(KEY));
    }

    #[test]
    fn clearing_a_disabled_key_never_revives_a_legacy_id() {
        let mut saved = settings();
        saved.insert(IDS_KEY.into(), format!("aussieadsb={KEY}"));
        let mut edit = Env::from([
            (SECRET.into(), String::new()),
            (NETWORKS_KEY.into(), "adsb-fi".into()),
        ]);
        restore(RELAY_APP, &mut edit, &saved).unwrap();
        saved.extend(edit);
        let mut app = crate::domain::CatalogApp {
            id: RELAY_APP.into(),
            env: saved,
            ..Default::default()
        };
        crate::adsb_networks::prepare(&mut app).unwrap();
        assert!(!app.env.values().any(|v| v.contains(KEY)));
        assert!(!relay_plan(&app.env).ports.contains_key(NETWORK));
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
            (IDS_KEY.into(), "adsb-fi=new-public-id".into()),
            (SECRET.into(), REDACTED.into()),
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
    fn reapplying_an_older_packed_key_is_not_a_settings_change() {
        let mut legacy = settings();
        legacy.remove(SECRET);
        legacy.insert(IDS_KEY.into(), "adsb-fi=public-id;aussieadsb=oldkey99".into());
        legacy.insert(CONFIG.into(), relay_config(&relay_plan(&legacy)));
        let mut automatic = Env::new();
        restore(RELAY_APP, &mut automatic, &legacy).unwrap();
        assert!(!crate::handlers::apps::settings_changed(RELAY_APP, &automatic, &legacy));
        let mut edit = Env::from([(IDS_KEY.into(), "adsb-fi=other-id".into())]);
        restore(RELAY_APP, &mut edit, &legacy).unwrap();
        assert!(crate::handlers::apps::settings_changed(RELAY_APP, &edit, &legacy));
    }

    #[test]
    fn a_padded_marker_cannot_move_the_saved_key_to_another_port() {
        for marker in [REDACTED.to_string(), format!(" {REDACTED} "), format!("{REDACTED}\n")] {
            let mut edit = Env::from([
                (SECRET.into(), marker.clone()),
                (PORTS_KEY.into(), "aussieadsb=32123".into()),
            ]);
            assert!(restore(RELAY_APP, &mut edit, &settings()).is_err(), "{marker:?}");
        }
        let mut same = Env::from([(SECRET.into(), format!(" {REDACTED} "))]);
        restore(RELAY_APP, &mut same, &settings()).unwrap();
        assert_eq!(same[SECRET], KEY);
        assert_eq!(same[PORTS_KEY], "aussieadsb=41234");
    }

    #[test]
    fn a_station_that_isnt_fed_keeps_its_key_without_a_port() {
        let mut saved = settings();
        saved.insert(NETWORKS_KEY.into(), "adsb-fi".into());
        saved.insert(PORTS_KEY.into(), String::new());
        let mut view = serde_json::to_value(&saved).unwrap();
        redact_secrets(&mut view);
        let mut edit: Env = serde_json::from_value(view).unwrap();
        restore(RELAY_APP, &mut edit, &saved).unwrap();
        assert_eq!(edit[SECRET], KEY);
        assert!(!relay_plan(&edit).ports.contains_key(NETWORK));
        let mut on = edit.clone();
        on.insert(NETWORKS_KEY.into(), "adsb-fi,aussieadsb".into());
        on.insert(SECRET.into(), REDACTED.into());
        assert!(restore(RELAY_APP, &mut on, &edit).is_err());
    }

    #[test]
    fn missing_or_mismatched_credentials_cannot_retarget_a_station() {
        let mut edit = Env::from([
            (SECRET.into(), REDACTED.into()),
            (PORTS_KEY.into(), "aussieadsb=12345".into()),
        ]);
        assert!(restore(RELAY_APP, &mut edit, &Env::new()).is_err());
        assert!(restore(RELAY_APP, &mut edit, &settings()).is_err());
        edit.insert(SECRET.into(), "replacement-id".into());
        edit.remove(PORTS_KEY);
        assert!(restore(RELAY_APP, &mut edit, &settings()).is_err());
        edit.insert(PORTS_KEY.into(), "aussieadsb=12234".into());
        restore(RELAY_APP, &mut edit, &settings()).unwrap();
        assert_eq!(edit[SECRET], "replacement-id");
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
        assert!(env[CONFIG].as_str().unwrap().contains("name=__REDACTED__"));
        let mut plain = json!({CONFIG:"adsb,feed.adsb.fi,30004,beast_reduce_plus_out"});
        let before = plain.clone();
        redact_secrets(&mut plain);
        assert_eq!(plain, before);
    }
}
