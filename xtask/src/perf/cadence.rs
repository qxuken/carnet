//! Resolve sampled texture versions independently of Instruments' nominal
//! frame counters, and measure the cadence of distinct presentations.
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub(super) type Pulses = HashMap<String, Vec<f64>>;
pub(super) type Write = (u64, f64, u64); // surface, end time, native frame

#[derive(Default)]
pub(super) struct CommandBuffer {
    pub reads: HashMap<u64, f64>,
    pub writes: HashMap<u64, f64>,
}

#[derive(Default, Clone, Debug, PartialEq)]
pub(super) struct Presentation {
    pub at: f64,
    pub duration_ms: f64,
    pub latency_ms: Option<f64>,
    pub display: String,
    // Raw buffer ID during sampling, native ID after resolution, or client
    // label for a direct trace. Never compare IDs across those stages.
    pub frame: u64,
}

const JITTER: f64 = 0.00025;

fn between(pulses: &[f64], start: f64, end: f64) -> &[f64] {
    let first = pulses.partition_point(|&t| t <= start + JITTER);
    let last = pulses.partition_point(|&t| t < end - JITTER);
    &pulses[first.min(last)..last]
}

/// A retained scanout surface can be rewritten while its ID stays the same.
/// Split only at measured hardware pulses and attribute the original latency
/// counter to the first sample alone.
pub(super) fn sample(surfaces: &[Presentation], vsync: &Pulses) -> Vec<Presentation> {
    let mut result = Vec::new();
    for s in surfaces {
        let stop = s.at + s.duration_ms / 1000.0;
        let inside = vsync
            .get(&s.display)
            .map_or(&[][..], |p| between(p, s.at, stop));
        if inside.is_empty() {
            result.push(s.clone());
            continue;
        }
        let mut current = s.clone();
        for &t in inside.iter().chain([&stop]) {
            current.duration_ms = 1000.0 * (t - current.at);
            result.push(current.clone());
            current.at = t;
            current.latency_ms = None;
        }
    }
    result
}

#[derive(Default)]
struct History(HashMap<u64, Vec<(f64, Option<u64>)>>);

impl History {
    fn insert(&mut self, surface: u64, end: f64, version: Option<u64>) {
        let list = self.0.entry(surface).or_default();
        let i = list.partition_point(|&event| event <= (end, version));
        list.insert(i, (end, version));
    }

    fn version(&self, surface: u64, at: f64) -> Option<u64> {
        let list = self.0.get(&surface)?;
        let n = list.partition_point(|&(t, _)| t <= at);
        list.get(n.checked_sub(1)?)?.1
    }
}

/// Freeze the app version at the compositor read. By scanout time the
/// drawable could already have been reused.
pub(super) fn resolve(
    samples: &[Presentation],
    writes: &[Write],
    buffers: &mut [CommandBuffer],
) -> (Vec<Presentation>, usize) {
    let mut history = History::default();
    let mut clients = HashSet::new();
    for &(surface, end, version) in writes {
        clients.insert(surface);
        history.insert(surface, end, Some(version));
    }
    let mut ambiguous = 0;
    let end = |b: &CommandBuffer| b.writes.values().copied().fold(0.0, f64::max);
    buffers.sort_by(|a, b| end(a).total_cmp(&end(b)));
    for buffer in buffers {
        let sources = |direct: bool| {
            buffer
                .reads
                .iter()
                .filter(|(surface, _)| !direct || clients.contains(*surface))
                .filter_map(|(&s, &t)| history.version(s, t))
                .collect::<HashSet<_>>()
        };
        let mut versions = sources(true);
        if versions.is_empty() {
            versions = sources(false);
        }
        let version = match versions.len() {
            0 => None,
            1 => versions.into_iter().next(),
            _ => {
                ambiguous += 1;
                None
            }
        };
        for (&surface, &t) in &buffer.writes {
            history.insert(surface, t, version);
        }
    }
    let mut resolved = samples
        .iter()
        .filter_map(|s| {
            Some(Presentation {
                frame: history.version(s.frame, s.at)?,
                ..s.clone()
            })
        })
        .collect::<Vec<_>>();
    resolved.sort_by(|a, b| a.at.total_cmp(&b.at));
    (resolved, ambiguous)
}

// Compensated summation keeps the old analyzer's precision at coverage
// boundaries when thousands of short intervals are added together.
pub(super) fn sum(times: impl Iterator<Item = f64>) -> f64 {
    let (mut total, mut error) = (0.0_f64, 0.0);
    for t in times {
        let next = total + t;
        error += if total.abs() >= t.abs() {
            (total - next) + t
        } else {
            (t - next) + total
        };
        total = next;
    }
    total + error
}

pub(super) fn distribution(values: impl IntoIterator<Item = f64>) -> Value {
    let mut v = values.into_iter().collect::<Vec<_>>();
    if v.is_empty() {
        return Value::Null;
    }
    v.sort_by(f64::total_cmp);
    let percentile = |p: f64| v[(v.len() as f64 * p).ceil() as usize - 1];
    json!({"count": v.len(), "mean": sum(v.iter().copied())/v.len() as f64,
        "p50": percentile(0.5), "p95": percentile(0.95), "p99": percentile(0.99), "maximum": v.last()})
}

fn hardware_hz(shown: &[&Presentation], vsync: &Pulses) -> Option<f64> {
    let first = shown.first()?;
    let last = shown.last()?;
    if !shown.iter().all(|s| s.display == first.display) {
        return None;
    }
    let p = vsync.get(&first.display)?;
    let start = p.partition_point(|&t| t < first.at - JITTER);
    let stop = p.partition_point(|&t| t <= last.at + JITTER);
    let p = &p[start..stop];
    if p.len() < 4 {
        return None;
    }
    let mut gaps = p.windows(2).map(|w| w[1] - w[0]).collect::<Vec<_>>();
    gaps.sort_by(f64::total_cmp);
    let period = (gaps[gaps.len() / 2] + gaps[(gaps.len() - 1) / 2]) / 2.0;
    (period > 0.0
        && period * gaps.len() as f64 >= 0.95 * (last.at - first.at)
        && p[0] <= first.at + 2.0 * period
        && p[p.len() - 1] >= last.at - 2.0 * period)
        .then(|| 1.0 / period)
}

pub(super) fn cadence(shown: &[&Presentation], vsync: &Pulses, reported_hz: Option<f64>) -> Value {
    let mut shown = shown.to_vec();
    shown.sort_by(|a, b| a.at.total_cmp(&b.at));
    let hardware = hardware_hz(&shown, vsync);
    let hz = hardware
        .or(reported_hz.filter(|n| *n > 0.0))
        .unwrap_or(120.0);
    let mut gaps = Vec::new();
    let mut events = Vec::new();
    let mut misses = 0;
    // Round from one origin. Slow presentations accumulate fractional slots.
    let slot = |s: &Presentation| ((s.at - shown[0].at) * hz).round_ties_even() as u64;
    for w in shown.windows(2) {
        let (a, b) = (w[0], w[1]);
        let ms = 1000.0 * (b.at - a.at);
        gaps.push(ms);
        let missed = slot(b).saturating_sub(slot(a)).saturating_sub(1);
        if missed == 0 {
            continue;
        }
        misses += missed;
        let intervening = vsync
            .get(&b.display)
            .filter(|_| a.display == b.display)
            .map(|p| between(p, a.at, b.at));
        events.push(
            json!({"at_seconds": b.at, "interval_ms": ms, "missed_slots": missed,
            "previous_surface_frame": a.frame, "surface_frame": b.frame,
            "intervening_hardware_vsync_seconds": intervening}),
        );
    }
    let seconds = sum(gaps.iter().copied()) / 1000.0;
    let n = gaps.len() as f64;
    json!({
        "displayed_fps": (seconds>0.0).then(|| n/seconds),
        "cadence_refresh_hz": hz, "hardware_refresh_hz": hardware,
        "displayed_frame_interval_ms": distribution(gaps),
        "missed_presentations": events, "missed_refresh_slots": misses,
        "missed_refresh_percent": (!shown.is_empty() && n>0.0).then(|| 100.0 * misses as f64/(n+misses as f64)),
    })
}
