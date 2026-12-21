//! Keep connector order and options in the original setting. The manager
//! removes paused outputs only when rendering the Docker environment.
use super::*;

pub const APP: &str = "ultrafeeder";
pub const FIELD: &str = "ULTRAFEEDER_CONFIG";
const PAUSED: &str = "AIRWAVES_PAUSED_BEAST";

pub(super) fn output(record: &str) -> Option<(String, String)> {
    let mut fields = record.split(',').map(str::trim);
    if fields.next()? != "adsb" {
        return None;
    }
    let host = normalize(fields.next()?);
    let port = fields.next()?.parse::<u16>().ok()?;
    if !matches!(
        fields.next()?,
        "beast_out" | "beast_reduce_out" | "beast_reduce_plus_out"
    ) {
        return None;
    }
    let dest = endpoint(&host, port, "tcp").0;
    Some((host, dest))
}

pub(super) fn paused(env: &Env, dest: &str) -> bool {
    value(env, PAUSED).split(';').any(|v| v == dest)
}

pub fn filter_runtime(env: &mut Env) {
    if let Some(mask) = env.remove(PAUSED) {
        if let Some(raw) = env.get_mut(FIELD) {
            *raw = raw
                .split(';')
                .filter(|r| !output(r).is_some_and(|(_, dest)| mask.split(';').any(|d| d == dest)))
                .collect::<Vec<_>>()
                .join(";");
        }
    }
}

pub(super) fn render(c: &AirwavesConfig) -> String {
    let mut env = recorded_app_env(c, APP);
    filter_runtime(&mut env);
    env.remove(FIELD).unwrap_or_default()
}

pub(super) fn owns(row: &Route) -> bool {
    row.adapter == "native" && row.source_app.as_deref() == Some(APP) && row.destination != APP
}

pub(super) fn edit(
    c: &AirwavesConfig,
    row: &Route,
    action: lifecycle::Action,
) -> Result<AirwavesConfig, AppError> {
    use lifecycle::Action;
    let mut next = c.clone();
    let invalid =
        || AppError::BadRequest("Review ambiguous Beast outputs in Ultrafeeder settings.".into());
    let mut records = next
        .apps
        .as_array_mut()
        .ok_or_else(invalid)?
        .iter_mut()
        .filter(|a| a["id"] == APP);
    let app = records.next().ok_or_else(invalid)?;
    if records.next().is_some() {
        return Err(invalid());
    }
    let mut env = recorded_app_env(c, APP);
    let raw = env.get(FIELD).ok_or_else(invalid)?;
    let mut connectors = raw.split(';').collect::<Vec<_>>();
    let mut matches = connectors
        .iter()
        .enumerate()
        .filter(|(_, r)| output(r).is_some_and(|(_, d)| d == row.destination));
    let (index, _) = matches.next().ok_or_else(invalid)?;
    if matches.next().is_some() {
        return Err(invalid());
    }
    let mut mask = value(&env, PAUSED)
        .split(';')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect::<BTreeSet<_>>();
    if action == Action::Pause {
        mask.insert(row.destination.clone());
    } else {
        mask.remove(&row.destination);
    }
    if action == Action::Remove {
        connectors.remove(index);
        env.insert(FIELD.into(), connectors.join(";"));
    }
    if mask.is_empty() {
        env.remove(PAUSED);
    } else {
        env.insert(
            PAUSED.into(),
            mask.into_iter().collect::<Vec<_>>().join(";"),
        );
    }
    app["env"] = serde_json::to_value(env)?;
    validate(Some(c), &next)?;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::super::tests::station;
    use super::*;
    use lifecycle::Action::*;
    use serde_json::json;

    fn fixture() -> (AirwavesConfig, Route) {
        let mut c = station();
        c.apps = json!([{"id":"ultrafeeder","env":{"TZ":"UTC","ULTRAFEEDER_CONFIG":"adsb,rx,30005,beast_in;adsb,feed.airplanes.live,30004,beast_reduce_plus_out,uuid=abc;mlat,server,31090,39003;adsb,other,31000,beast_out"}}]);
        let row = inventory(&c)
            .into_iter()
            .find(|r| r.destination == "airplanes-live")
            .unwrap();
        (c, row)
    }

    #[test]
    fn pause_survives_reload_and_preserves_unrelated_connectors() {
        let (c, row) = fixture();
        let paused = edit(&c, &row, Pause).unwrap();
        let loaded = serde_json::from_slice(&serde_json::to_vec(&paused).unwrap()).unwrap();
        assert_eq!(
            render(&loaded),
            "adsb,rx,30005,beast_in;mlat,server,31090,39003;adsb,other,31000,beast_out"
        );
        assert!(
            !inventory(&loaded)
                .iter()
                .find(|r| r.id == row.id)
                .unwrap()
                .enabled
        );
        assert_eq!(edit(&loaded, &row, Resume).unwrap().apps, c.apps);
        let removed = edit(&loaded, &row, Remove).unwrap();
        assert_eq!(render(&removed), render(&loaded));
        assert!(!inventory(&removed).iter().any(|r| r.id == row.id));
        let mut runtime = recorded_app_env(&loaded, APP);
        filter_runtime(&mut runtime);
        assert_eq!(runtime["TZ"], "UTC");
        assert!(!runtime.contains_key(PAUSED));
    }

    #[test]
    fn refuses_duplicates_on_resume_and_ambiguous_edits() {
        let (mut c, row) = fixture();
        let mut paused = edit(&c, &row, Pause).unwrap();
        paused
            .apps
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"airplanes-live","env":{"BEASTHOST":"airwaves-ultrafeeder"}}));
        assert!(edit(&paused, &row, Resume).is_err());
        c.apps[0]["env"][FIELD] =
            format!("{};adsb,FEED.AIRPLANES.LIVE.,30004,beast_out", render(&c)).into();
        assert!(edit(&c, &row, Remove).is_err());
    }
}
