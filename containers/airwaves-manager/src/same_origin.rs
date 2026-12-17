//! Refuses requests that another web site makes from the owner's browser.
//!
//! The manager API has no sign-in on the local network, so any page the
//! owner opens could otherwise POST to `http://airwaves-xxxxxx.local/api/v1/...`
//! (reboot, Wi-Fi, apps, restore) or open `/ws/logs/...` and read container
//! logs. Browsers send `Origin` on every cross-site POST, PUT, PATCH and
//! DELETE and on every WebSocket handshake, so those are refused unless the
//! Origin names the host the request was sent to (the control app is served
//! from the same address). Requests without an Origin (curl, the remote
//! relay, Desktop, other managers) are not browser cross-site requests and
//! pass, as do plain reads, which a browser won't let another site read
//! without CORS headers.

use axum::extract::Request;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;

/// The host part of a `Host` header or an origin's authority: no port, lower case.
fn host_only(authority: &str) -> String {
    let a = authority.trim().to_ascii_lowercase();
    if let Some(rest) = a.strip_prefix('[') {
        // [v6]:port
        return rest.split(']').next().unwrap_or("").to_string();
    }
    match a.rsplit_once(':') {
        Some((h, port)) if !h.contains(':') && port.chars().all(|c| c.is_ascii_digit()) => {
            h.to_string()
        }
        _ => a,
    }
}

/// Whether the request came from a page on another site.
pub fn cross_site(method: &Method, headers: &HeaderMap) -> bool {
    let upgrade = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let changes = !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    if !changes && !upgrade {
        return false;
    }
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    // Sandboxed frames and some redirects send the literal "null".
    let Some((_, authority)) = origin.split_once("://") else {
        return true;
    };
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    host_only(authority.split('/').next().unwrap_or("")) != host_only(host)
}

pub async fn guard(req: Request, next: Next) -> Response {
    if cross_site(req.method(), req.headers()) {
        tracing::warn!(
            "Refused a cross-site {} {} (Origin {:?})",
            req.method(),
            req.uri().path(),
            req.headers().get(header::ORIGIN)
        );
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "Requests from other web sites are not allowed"
            })),
        )
            .into_response();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn same_site_and_non_browser_requests_pass() {
        let same = headers(&[
            ("host", "airwaves-ab12cd.local"),
            ("origin", "http://airwaves-ab12cd.local"),
        ]);
        assert!(!cross_site(&Method::POST, &same));
        // nginx's $host drops the port; the browser's Origin keeps it.
        let port = headers(&[
            ("host", "192.168.1.20"),
            ("origin", "http://192.168.1.20:8081"),
        ]);
        assert!(!cross_site(&Method::PUT, &port));
        let v6 = headers(&[("host", "[fe80::1]"), ("origin", "http://[fe80::1]:80")]);
        assert!(!cross_site(&Method::DELETE, &v6));
        // curl, the remote relay and Desktop send no Origin.
        assert!(!cross_site(
            &Method::POST,
            &headers(&[("host", "localhost:8080")])
        ));
        // Vite dev server proxy.
        let dev = headers(&[
            ("host", "localhost:8080"),
            ("origin", "http://localhost:5000"),
        ]);
        assert!(!cross_site(&Method::POST, &dev));
    }

    #[test]
    fn other_sites_are_refused_for_changes_and_websockets() {
        let evil = headers(&[
            ("host", "airwaves-ab12cd.local"),
            ("origin", "http://evil.example"),
        ]);
        assert!(cross_site(&Method::POST, &evil));
        assert!(cross_site(&Method::DELETE, &evil));
        // Reads stay readable only by the same origin (no CORS headers).
        assert!(!cross_site(&Method::GET, &evil));
        let ws = headers(&[
            ("host", "airwaves-ab12cd.local"),
            ("origin", "https://evil.example"),
            ("upgrade", "websocket"),
        ]);
        assert!(cross_site(&Method::GET, &ws));
        let null = headers(&[("host", "airwaves-ab12cd.local"), ("origin", "null")]);
        assert!(cross_site(&Method::POST, &null));
        // A look-alike name is still another host.
        let lookalike = headers(&[
            ("host", "airwaves-ab12cd.local"),
            ("origin", "http://airwaves-ab12cd.local.evil.example"),
        ]);
        assert!(cross_site(&Method::POST, &lookalike));
    }
}
