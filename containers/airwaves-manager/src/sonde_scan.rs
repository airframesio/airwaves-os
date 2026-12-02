//! Radiosonde band scanning status from xng (`GET /api/sonde/scan`, xng
//! 0.35+): the part of 400-406 MHz each sonde radio watches, the signals in
//! it, and the sondes being decoded. Served at
//! `GET /api/v1/hardware/sdr/sonde-scan` for the control app.

use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

#[derive(Debug, Serialize, Deserialize, Default, PartialEq)]
pub struct SondeScanResponse {
    /// `ok`, `unsupported` (xng older than the scanner) or `unreachable`.
    pub state: String,
    /// One entry per scanning radio, as xng reports it.
    pub scanners: Vec<Value>,
}

/// What xng's answer means.
pub fn interpret(status: Option<u16>, body: Option<&str>) -> SondeScanResponse {
    let unreachable = || SondeScanResponse {
        state: "unreachable".into(),
        scanners: Vec::new(),
    };
    match status {
        Some(200) => match body.and_then(|b| serde_json::from_str::<Value>(b).ok()) {
            Some(v) => match v.get("scanners").and_then(Value::as_array) {
                Some(list) => SondeScanResponse {
                    state: "ok".into(),
                    scanners: list.clone(),
                },
                None => SondeScanResponse {
                    state: "unsupported".into(),
                    scanners: Vec::new(),
                },
            },
            // Older releases serve the dashboard page for unknown paths.
            None => SondeScanResponse {
                state: "unsupported".into(),
                scanners: Vec::new(),
            },
        },
        Some(404) => SondeScanResponse {
            state: "unsupported".into(),
            scanners: Vec::new(),
        },
        _ => unreachable(),
    }
}

/// GET /api/v1/hardware/sdr/sonde-scan
pub async fn get_sonde_scan() -> Json<SondeScanResponse> {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
    else {
        return Json(interpret(None, None));
    };
    let url = format!("{}/api/sonde/scan", crate::xng_live::base_url());
    let resp = match client.get(url).send().await {
        Ok(r) => r,
        Err(_) => return Json(interpret(None, None)),
    };
    let status = resp.status().as_u16();
    let body = resp.text().await.ok();
    Json(interpret(Some(status), body.as_deref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_xng_answers() {
        let ok = interpret(
            Some(200),
            Some(r#"{"scanners":[{"watch_lo_hz":400600000,"channels":[]}]}"#),
        );
        assert_eq!(ok.state, "ok");
        assert_eq!(ok.scanners.len(), 1);
        assert_eq!(
            interpret(Some(200), Some("<!doctype html>")).state,
            "unsupported"
        );
        assert_eq!(interpret(Some(404), None).state, "unsupported");
        assert_eq!(interpret(Some(502), None).state, "unreachable");
        assert_eq!(interpret(None, None).state, "unreachable");
    }
}
