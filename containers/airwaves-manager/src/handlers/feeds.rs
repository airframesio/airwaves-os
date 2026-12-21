use axum::extract::{Path, State};
use axum::Json;

use super::config::REDACTED;
use crate::domain::FeedConfig;
use crate::ports::ConfigPort;
use crate::{AppError, AppState};
use serde_json::Value;

/// Redact the response copy only. FeedConfig also serializes the stored
/// settings, so a serde skip on that type would silently erase credentials.
pub(super) fn hide_keys(feeds: &mut Value) {
    if let Some(rows) = feeds.as_object_mut() {
        for row in rows.values_mut() {
            // Legacy custom destinations could contain credentials in a URL.
            if row["host"].as_str().is_some_and(|h| h.contains(['@', '/', '?', '#'])) {
                row["host"] = REDACTED.into();
            }
            if let Some(key) = row.get_mut("api_key") {
                if !key.is_null() {
                    *key = Value::String(REDACTED.into());
                }
            }
        }
    }
}

/// Omission or a read-back placeholder keeps the current key. An explicit
/// empty string forgets it. Never move a retained key to another endpoint.
fn merge_key(row: &mut Value, old: Option<&Value>) -> Result<(), AppError> {
    if !row.is_object() {
        return Ok(());
    }
    if row["host"] == REDACTED {
        let prior = old.ok_or_else(|| AppError::BadRequest("Re-enter this feed destination.".into()))?;
        if ["id", "app_id", "feed_type", "protocol", "port"].iter().any(|k| row[*k] != prior[*k]) {
            return Err(AppError::BadRequest("Re-enter the destination before changing this route.".into()));
        }
        row["host"] = prior["host"].clone();
    }
    match row.get("api_key").and_then(Value::as_str) {
        Some("") => {
            row["api_key"] = Value::Null;
            return Ok(());
        }
        Some(value) if value != REDACTED => return Ok(()),
        _ => {}
    }
    let Some(previous) = old.filter(|v| v["api_key"].is_string()) else {
        if row["api_key"] == REDACTED {
            row["api_key"] = Value::Null;
        }
        return Ok(());
    };
    if ["id", "app_id", "feed_type", "protocol", "host", "port"]
        .iter()
        .any(|field| row[*field] != previous[*field])
    {
        return Err(AppError::BadRequest(
            "Replace or clear the saved feed key before changing its source or destination.".into(),
        ));
    }
    row["api_key"] = previous["api_key"].clone();
    Ok(())
}

pub(super) fn merge_keys(feeds: &mut Value, current: &Value, backup: bool) -> Result<(), AppError> {
    if let Some(rows) = feeds.as_object_mut() {
        for (id, row) in rows {
            // Backups are complete snapshots. Only placeholders reference
            // an existing key. An omitted or null key stays absent.
            if backup && row["host"] == REDACTED && row["api_key"].is_null() {
                row["api_key"] = "".into();
            }
            if !backup || row["api_key"] == REDACTED || row["host"] == REDACTED {
                merge_key(row, current.get(id))?;
            }
        }
    }
    Ok(())
}

/// List all configured feeds
pub async fn list_feeds(State(state): State<AppState>) -> Result<Json<Vec<FeedConfig>>, AppError> {
    let mut config = state.config.read_config().await?;
    hide_keys(&mut config.aggregators);
    let feeds: Vec<FeedConfig> = config
        .aggregators
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter_map(|(_, v)| serde_json::from_value::<FeedConfig>(v.clone()).ok())
                .collect()
        })
        .unwrap_or_default();
    Ok(Json(feeds))
}

/// Add or update a feed
pub async fn upsert_feed(
    State(state): State<AppState>,
    Json(feed): Json<FeedConfig>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _route_edit = crate::routes::EDIT.lock().await;
    let mut config = state.config.edit_config().await?;
    let before = config.clone();
    let mut feed_value = serde_json::to_value(&feed)?;
    merge_key(&mut feed_value, config.aggregators.get(&feed.id))?;

    if let Some(obj) = config.aggregators.as_object_mut() {
        obj.insert(feed.id.clone(), feed_value);
    } else {
        // Initialize as empty object if not already
        let mut obj = serde_json::Map::new();
        obj.insert(feed.id.clone(), feed_value);
        config.aggregators = serde_json::Value::Object(obj);
    }

    crate::routes::validate(Some(&before), &config)?;
    config.save().await?;
    Ok(Json(serde_json::json!({"status": "saved", "id": feed.id})))
}

/// Delete a feed
pub async fn delete_feed(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _route_edit = crate::routes::EDIT.lock().await;
    let mut config = state.config.edit_config().await?;

    if let Some(obj) = config.aggregators.as_object_mut() {
        obj.remove(&id);
    }

    config.save().await?;
    Ok(Json(serde_json::json!({"status": "deleted", "id": id})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> Value {
        json!({"one": {"id":"one", "name":"first", "feed_type":"dedicated_app",
            "host":"example.test", "port":123, "protocol":"tcp", "enabled":true,
            "api_key":"marked-private-value"}})
    }

    #[test]
    fn credential_urls_are_private_even_for_keyless_rows() {
        let stored = json!({"a":{"host":"https://u:marked@host/feed", "id":"a"}});
        let mut view = stored.clone();
        hide_keys(&mut view);
        assert!(!view.to_string().contains("marked"));
        merge_keys(&mut view, &stored, true).unwrap();
        assert_eq!(view["a"]["host"], stored["a"]["host"]);
        assert!(view["a"]["api_key"].is_null());
    }

    #[test]
    fn keyless_backup_never_inherits_a_key() {
        let stored = fixture();
        for mut backup in [json!({"one":{"host":"other"}}), json!({"one":{"api_key":null}})] {
            merge_keys(&mut backup, &stored, true).unwrap();
            assert!(backup["one"]["api_key"].is_null());
        }
        let mut backup = stored.clone();
        hide_keys(&mut backup);
        backup["one"]["port"] = json!(5555);
        assert!(merge_keys(&mut backup, &stored, true).is_err());
    }

    #[test]
    fn feed_and_config_reads_hide_keys_without_erasing_them() {
        let stored = fixture();
        let mut view = stored.clone();
        hide_keys(&mut view);
        assert!(!view.to_string().contains("marked-private-value"));
        let record: FeedConfig = serde_json::from_value(view["one"].clone()).unwrap();
        assert_eq!(record.api_key.as_deref(), Some(REDACTED));
        view["one"]["name"] = json!("renamed");
        merge_keys(&mut view, &stored, false).unwrap();
        assert_eq!(view["one"]["api_key"], "marked-private-value");
        assert_eq!(view["one"]["name"], "renamed");
    }

    #[test]
    fn key_updates_keep_replace_forget_and_reject_retargeting() {
        let stored = fixture();
        let old = stored.get("one");
        let mut row = stored["one"].clone();
        row.as_object_mut().unwrap().remove("api_key");
        merge_key(&mut row, old).unwrap();
        assert_eq!(row["api_key"], "marked-private-value");
        row["api_key"] = json!(REDACTED);
        row["host"] = json!("another.test");
        assert!(merge_key(&mut row, old).is_err());
        row["api_key"] = json!("replacement");
        merge_key(&mut row, old).unwrap();
        assert_eq!(row["api_key"], "replacement");
        row["api_key"] = json!("");
        merge_key(&mut row, old).unwrap();
        assert!(row["api_key"].is_null());
        row["api_key"] = json!(REDACTED);
        merge_key(&mut row, None).unwrap();
        assert!(row["api_key"].is_null());
    }
}
