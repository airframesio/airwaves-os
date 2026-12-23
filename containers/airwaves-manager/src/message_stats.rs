//! Decoded-message counts in one-minute buckets for the last 24 hours.
//!
//! Every path that collects messages (decoder logs, the UDP ingest, messages
//! forwarded from other nodes, and the xng poller) records them here, by
//! decoder and by message type. `GET /api/v1/messages/stats` serves the
//! dashboard's activity chart, the message rate and each app's rate from it.
//! Counts live in memory only, so they start again when the manager restarts.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{LazyLock, Mutex};

use serde::Serialize;

/// Minutes of history kept.
pub const HISTORY_MINUTES: i64 = 24 * 60;

/// Complete minutes the "per minute" rate is averaged over.
const RATE_MINUTES: i64 = 5;

#[derive(Default, Clone)]
struct Bucket {
    /// Unix minute (seconds / 60).
    minute: i64,
    total: u64,
    by_decoder: BTreeMap<String, u64>,
    by_type: BTreeMap<String, u64>,
    /// By decoder and message type together, so one decoder's share of a
    /// type can be told apart (xng's ACARS next to acarsdec's).
    by_decoder_type: BTreeMap<(String, String), u64>,
    /// Signal level (dB) by decoder: (sum, count).
    signal: BTreeMap<String, (f64, u32)>,
}

#[derive(Default)]
pub struct MessageStats {
    buckets: VecDeque<Bucket>,
    /// Unix seconds when counting started (manager start).
    started: i64,
}

static STATS: LazyLock<Mutex<MessageStats>> = LazyLock::new(|| {
    Mutex::new(MessageStats {
        buckets: VecDeque::new(),
        started: chrono::Utc::now().timestamp(),
    })
});

/// Record `count` messages from `decoder` of `message_type`, now.
pub fn record(decoder: &str, message_type: &str, count: u64) {
    if count == 0 {
        return;
    }
    let now = chrono::Utc::now().timestamp();
    STATS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .add(now, decoder, message_type, count);
}

/// Record the signal level (dB) of one message from `decoder`, now.
pub fn record_signal(decoder: &str, level: Option<f64>) {
    let Some(level) = level.filter(|l| l.is_finite() && (-200.0..=100.0).contains(l)) else {
        return;
    };
    let now = chrono::Utc::now().timestamp();
    STATS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .add_signal(now, decoder, level);
}

/// Messages counted in the minutes `[from_minute, to_minute)` (Unix minutes),
/// with the average signal level by decoder.
pub fn counts_between(from_minute: i64, to_minute: i64) -> (Counts, BTreeMap<String, f64>) {
    STATS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .between(from_minute, to_minute)
}

/// Messages of `message_type` from `decoder` in the last `minutes` minutes
/// (the current one included).
pub fn decoder_type_count(decoder: &str, message_type: &str, minutes: i64) -> u64 {
    let now = chrono::Utc::now().timestamp().div_euclid(60);
    let key = (decoder.to_string(), message_type.to_string());
    STATS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .buckets
        .iter()
        .filter(|b| b.minute > now - minutes)
        .filter_map(|b| b.by_decoder_type.get(&key))
        .sum()
}

/// The stats as served by the API: `minutes` of history in `bucket_minutes`
/// buckets, oldest first.
pub fn snapshot(minutes: i64, bucket_minutes: i64) -> StatsResponse {
    let now = chrono::Utc::now().timestamp();
    STATS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .response(now, minutes, bucket_minutes)
}

#[derive(Debug, Serialize, Default, PartialEq)]
pub struct Counts {
    pub total: u64,
    pub by_decoder: BTreeMap<String, u64>,
    pub by_type: BTreeMap<String, u64>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct SeriesPoint {
    /// Bucket start, RFC 3339 UTC.
    pub t: String,
    pub total: u64,
    pub by_decoder: BTreeMap<String, u64>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Rate {
    /// Messages per minute, averaged over the last complete minutes (up to
    /// five, fewer right after a restart).
    pub total: f64,
    pub by_decoder: BTreeMap<String, f64>,
    pub by_type: BTreeMap<String, f64>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct StatsResponse {
    /// When counting started (the manager's start), RFC 3339 UTC.
    pub since: String,
    pub bucket_minutes: i64,
    pub series: Vec<SeriesPoint>,
    pub per_minute: Rate,
    /// Messages in the current, still running minute.
    pub this_minute: Counts,
    /// Sums over the whole window.
    pub window: Counts,
}

fn rfc3339(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

impl MessageStats {
    fn add(&mut self, now: i64, decoder: &str, message_type: &str, count: u64) {
        let minute = now.div_euclid(60);
        if self.buckets.back().map(|b| b.minute) != Some(minute) {
            self.buckets.push_back(Bucket {
                minute,
                ..Bucket::default()
            });
        }
        let b = self.buckets.back_mut().expect("bucket just pushed");
        b.total += count;
        *b.by_decoder.entry(decoder.to_string()).or_default() += count;
        *b.by_type.entry(message_type.to_string()).or_default() += count;
        *b.by_decoder_type
            .entry((decoder.to_string(), message_type.to_string()))
            .or_default() += count;
        while self
            .buckets
            .front()
            .is_some_and(|f| f.minute <= minute - HISTORY_MINUTES)
        {
            self.buckets.pop_front();
        }
    }

    fn bucket_at(&mut self, now: i64) -> &mut Bucket {
        let minute = now.div_euclid(60);
        if self.buckets.back().map(|b| b.minute) != Some(minute) {
            self.buckets.push_back(Bucket {
                minute,
                ..Bucket::default()
            });
        }
        self.buckets.back_mut().expect("bucket just pushed")
    }

    fn add_signal(&mut self, now: i64, decoder: &str, level: f64) {
        let e = self
            .bucket_at(now)
            .signal
            .entry(decoder.to_string())
            .or_default();
        e.0 += level;
        e.1 += 1;
    }

    fn between(&self, from_minute: i64, to_minute: i64) -> (Counts, BTreeMap<String, f64>) {
        let mut c = Counts::default();
        let mut signal: BTreeMap<String, (f64, u32)> = BTreeMap::new();
        for b in self
            .buckets
            .iter()
            .filter(|b| b.minute >= from_minute && b.minute < to_minute)
        {
            add_counts(&mut c, b);
            for (k, (sum, n)) in &b.signal {
                let e = signal.entry(k.clone()).or_default();
                e.0 += sum;
                e.1 += n;
            }
        }
        let avg = signal
            .into_iter()
            .filter(|(_, (_, n))| *n > 0)
            .map(|(k, (sum, n))| (k, (sum / f64::from(n) * 10.0).round() / 10.0))
            .collect();
        (c, avg)
    }

    fn response(&self, now: i64, minutes: i64, bucket_minutes: i64) -> StatsResponse {
        let minutes = minutes.clamp(1, HISTORY_MINUTES);
        let bucket_minutes = bucket_minutes.clamp(1, minutes);
        let current = now.div_euclid(60);
        // Align buckets to multiples of bucket_minutes so the chart's x axis
        // doesn't shift every minute.
        let last_start = current - current.rem_euclid(bucket_minutes);
        let count = (minutes + bucket_minutes - 1) / bucket_minutes;
        let first_start = last_start - (count - 1) * bucket_minutes;

        let mut series: Vec<SeriesPoint> = (0..count)
            .map(|i| SeriesPoint {
                t: rfc3339((first_start + i * bucket_minutes) * 60),
                total: 0,
                by_decoder: BTreeMap::new(),
            })
            .collect();
        let mut window = Counts::default();
        let mut this_minute = Counts::default();
        let mut rate_counts = Counts::default();

        // Complete minutes in the rate window that the manager was running.
        let started_minute = self.started.div_euclid(60);
        let rate_from = (current - RATE_MINUTES).max(started_minute);
        let rate_minutes = (current - rate_from).max(0);

        for b in &self.buckets {
            if b.minute >= first_start {
                let idx = ((b.minute - first_start) / bucket_minutes) as usize;
                if let Some(p) = series.get_mut(idx) {
                    p.total += b.total;
                    for (k, v) in &b.by_decoder {
                        *p.by_decoder.entry(k.clone()).or_default() += v;
                    }
                }
                add_counts(&mut window, b);
            }
            if b.minute == current {
                add_counts(&mut this_minute, b);
            } else if b.minute >= rate_from {
                add_counts(&mut rate_counts, b);
            }
        }

        // Right after a restart there is no complete minute yet: fall back to
        // the running minute, scaled by the seconds elapsed.
        let per_minute = if rate_minutes > 0 {
            scale(&rate_counts, 1.0 / rate_minutes as f64)
        } else {
            let elapsed = (now - self.started.max(current * 60)).max(1) as f64;
            scale(&this_minute, 60.0 / elapsed.max(10.0))
        };

        StatsResponse {
            since: rfc3339(self.started),
            bucket_minutes,
            series,
            per_minute,
            this_minute,
            window,
        }
    }
}

fn add_counts(c: &mut Counts, b: &Bucket) {
    c.total += b.total;
    for (k, v) in &b.by_decoder {
        *c.by_decoder.entry(k.clone()).or_default() += v;
    }
    for (k, v) in &b.by_type {
        *c.by_type.entry(k.clone()).or_default() += v;
    }
}

fn scale(c: &Counts, f: f64) -> Rate {
    let r = |v: u64| (v as f64 * f * 10.0).round() / 10.0;
    Rate {
        total: r(c.total),
        by_decoder: c
            .by_decoder
            .iter()
            .map(|(k, v)| (k.clone(), r(*v)))
            .collect(),
        by_type: c.by_type.iter().map(|(k, v)| (k.clone(), r(*v))).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_800_000_000; // a minute boundary (divisible by 60)

    fn stats() -> MessageStats {
        MessageStats {
            buckets: VecDeque::new(),
            started: T0 - 3600,
        }
    }

    #[test]
    fn rate_averages_the_last_complete_minutes() {
        let mut s = stats();
        for m in 0..5 {
            s.add(T0 + m * 60 + 5, "xng", "acars", 10);
        }
        s.add(T0 + 5 * 60 + 1, "xng", "acars", 3); // running minute
        let r = s.response(T0 + 5 * 60 + 30, 60, 15);
        assert_eq!(r.per_minute.total, 10.0);
        assert_eq!(r.per_minute.by_decoder["xng"], 10.0);
        assert_eq!(r.per_minute.by_type["acars"], 10.0);
        assert_eq!(r.this_minute.total, 3);
        assert_eq!(r.window.total, 53);
    }

    #[test]
    fn series_is_aligned_and_zero_filled() {
        let mut s = stats();
        s.add(T0 + 10, "acarsdec", "acars", 4);
        s.add(T0 + 16 * 60, "dumpvdl2", "vdl2", 6);
        let r = s.response(T0 + 59 * 60, 60, 15);
        assert_eq!(r.series.len(), 4);
        assert_eq!(r.bucket_minutes, 15);
        let totals: Vec<u64> = r.series.iter().map(|p| p.total).collect();
        assert_eq!(totals, vec![4, 6, 0, 0]);
        assert_eq!(r.series[0].t, rfc3339(T0));
        assert_eq!(r.series[1].by_decoder["dumpvdl2"], 6);
    }

    #[test]
    fn old_minutes_are_dropped() {
        let mut s = stats();
        s.add(T0, "xng", "acars", 1);
        s.add(T0 + HISTORY_MINUTES * 60, "xng", "acars", 2);
        assert_eq!(s.buckets.len(), 1);
        assert_eq!(s.buckets[0].total, 2);
    }

    #[test]
    fn counts_between_sums_whole_minutes_and_averages_signal() {
        let mut s = stats();
        s.add(T0, "acarsdec", "acars", 4);
        s.add_signal(T0, "acarsdec", -10.0);
        s.add_signal(T0 + 61, "acarsdec", -20.0);
        s.add(T0 + 4 * 60, "dumpvdl2", "vdl2", 6);
        s.add(T0 + 5 * 60, "dumpvdl2", "vdl2", 100);
        let m = T0 / 60;
        let (c, signal) = s.between(m, m + 5);
        assert_eq!(c.total, 10);
        assert_eq!(c.by_decoder["acarsdec"], 4);
        assert_eq!(c.by_type["vdl2"], 6);
        assert_eq!(signal["acarsdec"], -15.0);
    }

    #[test]
    fn rate_right_after_start_uses_the_running_minute() {
        let mut s = MessageStats {
            buckets: VecDeque::new(),
            started: T0,
        };
        s.add(T0 + 20, "xng", "ais", 10);
        let r = s.response(T0 + 30, 60, 15);
        // 10 messages in 30 s = 20 per minute.
        assert_eq!(r.per_minute.total, 20.0);
    }
}
