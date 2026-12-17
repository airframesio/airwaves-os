//! xng's connection to the Airframes feed gateway (`GET /api/airframes`,
//! xng 0.38+): whether it is connected, as which account, and the state of
//! each feed with its radio's health. Served at
//! `GET /api/v1/apps/xng/airframes` for the Feed Airframes page.

use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

#[derive(Debug, Serialize, Deserialize, Default, PartialEq)]
pub struct GatewayResponse {
    /// `ok`, `off` (xng runs no gateway connection: feeding is off or it
    /// feeds per port), `unsupported` (xng older than 0.38) or `unreachable`.
    pub state: String,
    /// xng's answer as it sent it, when `state` is `ok`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateway: Option<Value>,
}

/// What xng's answer means.
pub fn interpret(status: Option<u16>, body: Option<&str>) -> GatewayResponse {
    let state = |s: &str| GatewayResponse {
        state: s.into(),
        gateway: None,
    };
    match status {
        Some(200) => match body.and_then(|b| serde_json::from_str::<Value>(b).ok()) {
            Some(v) if v.get("enabled").and_then(Value::as_bool) == Some(false) => state("off"),
            Some(v) if v.get("connected").is_some() => GatewayResponse {
                state: "ok".into(),
                gateway: Some(v),
            },
            // Older releases serve the dashboard page for unknown paths.
            _ => state("unsupported"),
        },
        Some(404) => state("unsupported"),
        _ => state("unreachable"),
    }
}

/// GET /api/v1/apps/xng/airframes
pub async fn get_gateway() -> Json<GatewayResponse> {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
    else {
        return Json(interpret(None, None));
    };
    let url = format!("{}/api/airframes", crate::xng_live::base_url());
    let resp = match client.get(url).send().await {
        Ok(r) => r,
        Err(_) => return Json(interpret(None, None)),
    };
    let status = resp.status().as_u16();
    // A body cut off mid-read is a communication failure, not an old xng.
    match resp.text().await {
        Ok(body) => Json(interpret(Some(status), Some(&body))),
        Err(_) => Json(interpret(None, None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_xng_answers() {
        let ok = interpret(
            Some(200),
            Some(
                r#"{"enabled":true,"connected":true,"transport":"quic","feeds":[{"key":"acars:0","state":"open"}]}"#,
            ),
        );
        assert_eq!(ok.state, "ok");
        assert_eq!(ok.gateway.unwrap()["feeds"][0]["state"], "open");
        assert_eq!(
            interpret(Some(200), Some(r#"{"enabled":false}"#)).state,
            "off"
        );
        assert_eq!(
            interpret(Some(200), Some("<!doctype html>")).state,
            "unsupported"
        );
        assert_eq!(interpret(Some(404), None).state, "unsupported");
        assert_eq!(interpret(None, None).state, "unreachable");
    }
}
