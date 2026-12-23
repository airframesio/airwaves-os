//! Building blocks for per-destination feeder stats, shared by the ADS-B
//! networks page (`adsb_stats`) and any other kind of network list:
//! label/value facts, links, a 24-hour in-memory history with uptime
//! buckets, counter rates, reading files and logs inside an app's container,
//! and recording IDs a client made for itself.
//!
//! A stats module keeps its own `History` and `Rates`, samples its apps once
//! a minute, calls `History::record` per network, and builds its view with
//! `History::buckets`. Nothing here is written to disk.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use chrono::{TimeZone, Utc};
use serde::Serialize;

use crate::AppState;

/// History kept per network.
pub const KEEP_SECS: i64 = 24 * 3600;
/// Buckets in a 24-hour history (30 minutes each).
pub const BUCKETS: i64 = 48;
pub const EXEC_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Serialize, Clone, Default, PartialEq)]
pub struct Fact {
    pub label: String,
    pub value: String,
}

pub fn fact(label: &str, value: impl Into<String>) -> Fact {
    Fact {
        label: label.into(),
        value: value.into(),
    }
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Link {
    pub label: String,
    pub url: String,
}

/// A link, only when it is https.
pub fn link(label: &str, url: &str) -> Option<Link> {
    url.starts_with("https://").then(|| Link {
        label: label.into(),
        url: url.into(),
    })
}

#[derive(Debug, Serialize, Clone, Default, PartialEq)]
pub struct Bucket {
    pub start: String,
    /// Share of samples connected, when any were taken.
    pub uptime: Option<f64>,
    pub sent_bytes_per_s: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
struct Point {
    t: i64,
    up: Option<bool>,
    bps: Option<f64>,
}

/// Up/down and data rate per network over the last 24 hours.
#[derive(Debug, Default)]
pub struct History {
    points: HashMap<String, VecDeque<Point>>,
}

impl History {
    pub fn record(&mut self, id: &str, now: i64, up: Option<bool>, bps: Option<f64>) {
        let points = self.points.entry(id.to_string()).or_default();
        points.push_back(Point { t: now, up, bps });
        while points.front().is_some_and(|p| now - p.t > KEEP_SECS) {
            points.pop_front();
        }
    }

    /// Forget networks that are no longer fed.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.points.retain(|id, _| keep(id));
    }

    /// 48 half-hour buckets ending now, and the share of all samples up.
    pub fn buckets(&self, id: &str, now: i64) -> (Vec<Bucket>, Option<f64>) {
        let width = KEEP_SECS / BUCKETS;
        let start = now - KEEP_SECS;
        let mut sums = vec![(0u32, 0u32, 0f64, 0u32); BUCKETS as usize];
        let (mut up_all, mut known_all) = (0u32, 0u32);
        for p in self.points.get(id).into_iter().flatten() {
            // A sample taken this second belongs to the last bucket.
            if p.t < start || p.t > now {
                continue;
            }
            let i = ((p.t - start) / width).min(BUCKETS - 1);
            let s = &mut sums[i as usize];
            if let Some(up) = p.up {
                s.1 += 1;
                known_all += 1;
                if up {
                    s.0 += 1;
                    up_all += 1;
                }
            }
            if let Some(b) = p.bps {
                s.2 += b;
                s.3 += 1;
            }
        }
        let out = sums
            .iter()
            .enumerate()
            .map(|(i, (up, known, bps, n))| Bucket {
                start: Utc
                    .timestamp_opt(start + i as i64 * width, 0)
                    .single()
                    .map(|t| t.to_rfc3339())
                    .unwrap_or_default(),
                uptime: (*known > 0).then(|| *up as f64 / *known as f64),
                sent_bytes_per_s: (*n > 0).then(|| bps / *n as f64),
            })
            .collect();
        (out, (known_all > 0).then(|| up_all as f64 / known_all as f64))
    }
}

/// Per-second rates from cumulative counters.
#[derive(Debug, Default)]
pub struct Rates {
    last: HashMap<String, (Instant, u64)>,
}

impl Rates {
    /// The rate since the previous call with this key (none the first time,
    /// or when the counter went back, as after a restart).
    pub fn rate(&mut self, key: &str, total: u64) -> Option<f64> {
        let now = Instant::now();
        let (at, before) = self.last.insert(key.to_string(), (now, total))?;
        let secs = now.duration_since(at).as_secs_f64();
        (secs >= 1.0 && total >= before).then(|| (total - before) as f64 / secs)
    }
}

/// Output of a command inside an app's container (stdout, capped).
pub async fn exec(state: &AppState, container: &str, cmd: &[&str]) -> Option<String> {
    state.docker.exec_output(container, cmd, EXEC_TIMEOUT).await.ok()
}

/// The container's last log lines; empty when Docker doesn't answer in time
/// (a stalled read must not hold up the sampler).
pub async fn logs(state: &AppState, container: &str, tail: usize) -> String {
    use crate::ports::DockerPort;
    tokio::time::timeout(EXEC_TIMEOUT, state.docker.get_logs(container, tail))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

/// Total bytes a container has sent.
pub async fn bytes_sent(state: &AppState, container: &str) -> Option<u64> {
    tokio::time::timeout(EXEC_TIMEOUT, state.docker.network_bytes(container))
        .await
        .ok()?
        .ok()
        .map(|(_, tx)| tx)
}

/// Write a value a client made for itself (a station key, a serial) into
/// the app's recorded settings, unless it already has one, so re-creating
/// the container keeps the same station.
pub async fn record_learned(state: &AppState, app: &str, key: &str, value: &str) {
    let _route_edit = crate::routes::EDIT.lock().await;
    let Ok(mut config) = state.config.edit_config().await else { return };
    let Some(apps) = config.apps.as_array_mut() else { return };
    let mut matches = apps
        .iter_mut()
        .filter(|a| a.get("id").and_then(|v| v.as_str()) == Some(app));
    let (Some(record), None) = (matches.next(), matches.next()) else { return };
    let Some(record) = record.as_object_mut() else { return };
    let env = record
        .entry("env")
        .or_insert_with(|| serde_json::Value::Object(Default::default()));
    let Some(env) = env.as_object_mut() else { return };
    if env
        .get(key)
        .and_then(|v| v.as_str())
        .is_some_and(|v| !v.trim().is_empty())
    {
        return;
    }
    env.insert(key.to_string(), value.into());
    match config.save().await {
        Ok(_) => tracing::info!("{app}: kept the {key} it made, so re-creating it keeps the same station"),
        Err(e) => tracing::warn!("{app}: could not record {key}: {e}"),
    }
}

/// "45 s", "12 min", "5 h", "3 days".
pub fn describe_duration(secs: u64) -> String {
    match secs {
        s if s < 120 => format!("{s} s"),
        s if s < 7200 => format!("{} min", s / 60),
        s if s < 172_800 => format!("{} h", s / 3600),
        s => format!("{} days", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_buckets_and_uptime() {
        let now = 1_766_000_000;
        let mut h = History::default();
        h.record("x", now - KEEP_SECS - 5, Some(false), None);
        for i in (0..120).rev() {
            h.record("x", now - 60 * i, Some(i % 4 != 0), Some(100.0));
        }
        let (b, uptime) = h.buckets("x", now);
        assert_eq!(b.len(), BUCKETS as usize);
        assert_eq!(uptime, Some(0.75), "the oldest point fell out of the window");
        assert!(b[1..40].iter().all(|x| x.uptime.is_none()));
        assert_eq!(b.last().unwrap().sent_bytes_per_s, Some(100.0));
        let (empty, none) = h.buckets("y", now);
        assert_eq!(empty.len(), BUCKETS as usize);
        assert_eq!(none, None);
        h.retain(|id| id != "x");
        assert_eq!(h.buckets("x", now).1, None);
    }

    #[test]
    fn history_window_edges() {
        let now = 1_766_000_000;
        let mut h = History::default();
        h.record("x", now - KEEP_SECS - 1, Some(false), None);
        h.record("x", now, Some(true), None);
        let (b, uptime) = h.buckets("x", now);
        assert_eq!(uptime, Some(1.0), "a sample just before the window is left out");
        assert_eq!(b.last().unwrap().uptime, Some(1.0), "a sample taken now is in the last bucket");
        assert_eq!(b[0].uptime, None);
    }

    #[test]
    fn rates_skip_first_and_reset() {
        let mut r = Rates::default();
        assert_eq!(r.rate("a", 100), None);
        assert_eq!(r.rate("a", 200), None, "less than a second apart");
        r.last.insert("a".into(), (Instant::now() - Duration::from_secs(10), 100));
        assert_eq!(r.rate("a", 1100).map(|v| v.round()), Some(100.0));
        r.last.insert("a".into(), (Instant::now() - Duration::from_secs(10), 5000));
        assert_eq!(r.rate("a", 10), None, "a restart resets the counter");
    }

    #[test]
    fn durations_in_words() {
        assert_eq!(describe_duration(45), "45 s");
        assert_eq!(describe_duration(3960), "66 min");
        assert_eq!(describe_duration(18_000), "5 h");
        assert_eq!(describe_duration(400_000), "4 days");
    }
}
