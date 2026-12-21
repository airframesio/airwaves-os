//! The acarsdec output server is independent of the manager's JSON stream.
//! Preserve its destination on pause, but override image defaults at runtime.
use super::*;
use crate::handlers::apps::{configure_acarsdec_output_policy, ACARSDEC_FORWARD_TO_HUB_KEY};
use lifecycle::Action;

pub const APP: &str = "acarsdec";
pub(crate) const PAUSED: &str = "AIRWAVES_PAUSED_ACARS_OUTPUT";
const FIELDS: [&str; 3] = ["OUTPUT_SERVER", "OUTPUT_SERVER_PORT", "OUTPUT_SERVER_MODE"];

pub(super) fn owns(row: &Route) -> bool {
    row.adapter == "native" && row.source_app.as_deref() == Some(APP) && row.data_class == "acars"
}

pub(crate) fn paused(env: &Env) -> bool {
    value(env, PAUSED) == "true"
}

fn clear(env: &mut Env) {
    for field in FIELDS {
        env.insert(field.into(), String::new());
    }
    if let Some(flag) = env.get_mut(ACARSDEC_FORWARD_TO_HUB_KEY) {
        *flag = "false".into();
    }
}

pub fn filter_runtime(env: &mut Env) {
    if paused(env) {
        clear(env);
    }
    env.remove(PAUSED);
}

pub(super) fn render(c: &AirwavesConfig) -> Env {
    let mut env = recorded_app_env(c, APP);
    filter_runtime(&mut env);
    env.retain(|k, _| FIELDS.contains(&k.as_str()) || k == ACARSDEC_FORWARD_TO_HUB_KEY);
    env
}

pub(super) fn edit(c: &AirwavesConfig, action: Action) -> Result<AirwavesConfig, AppError> {
    let invalid = || {
        AppError::BadRequest(
            "Review the output server in acarsdec settings before changing it.".into(),
        )
    };
    let mut next = c.clone();
    let mut records = next
        .apps
        .as_array_mut()
        .ok_or_else(invalid)?
        .iter_mut()
        .filter(|a| a["id"] == APP);
    let record = records.next().ok_or_else(invalid)?;
    if records.next().is_some() {
        return Err(invalid());
    }
    let mut env = recorded_app_env(c, APP);
    match action {
        Action::Pause => {
            env.insert(PAUSED.into(), "true".into());
        }
        Action::Remove => {
            env.remove(PAUSED);
            clear(&mut env);
        }
        Action::Resume => {
            env.remove(PAUSED);
            let mut app = CatalogApp {
                id: APP.into(),
                env: env.clone(),
                ..Default::default()
            };
            let hub = crate::handlers::apps::recorded_app_ids(c)
                .iter()
                .any(|id| id == "acarshub");
            configure_acarsdec_output_policy(&mut app, hub)?;
            if app.env != env
                || !matches!(
                    value(&env, "OUTPUT_SERVER_MODE")
                        .to_ascii_lowercase()
                        .as_str(),
                    "udp" | "tcp" | "zmq"
                )
            {
                return Err(invalid());
            }
        }
    }
    record["env"] = serde_json::to_value(env)?;
    validate(Some(c), &next)?;
    Ok(next)
}
