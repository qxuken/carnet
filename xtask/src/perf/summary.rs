use super::{
    BUDGET_MS, PHASES,
    cadence::{Presentation, cadence, distribution, sum},
    trace::Trace,
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path};

#[derive(Deserialize)]
struct Frame {
    phase: String,
    #[serde(default)]
    frame: u64,
    #[serde(default)]
    elapsed_ms: f64,
    frame_started_ms: Option<f64>,
    cpu_work_ms: f64,
    cpu_total_ms: f64,
    render_submit_ms: f64,
    #[serde(default)]
    maintenance_ms: f64,
    acquire_wait_ms: f64,
    #[serde(default)]
    view_ms: f64,
    #[serde(default)]
    layout_ms: f64,
}
impl Frame {
    fn start(&self) -> Option<f64> {
        self.frame_started_ms
            .filter(|t| t.is_finite())
            .map(|t| t / 1000.0)
    }
}

pub(super) struct Cpu {
    pub metadata: Value,
    frames: Vec<Frame>,
    duration: f64,
}
impl Cpu {
    pub fn read(folder: &Path) -> Result<Self> {
        let metadata: Value = serde_json::from_slice(&fs::read(folder.join("metadata.json"))?)?;
        let duration = metadata["duration_per_phase_seconds"]
            .as_f64()
            .context("missing phase duration")?;
        ensure!(duration > 0.0, "invalid phase duration");
        let frames = csv::Reader::from_path(folder.join("frames.csv"))?
            .deserialize()
            .collect::<csv::Result<_>>()?;
        Ok(Self {
            metadata,
            frames,
            duration,
        })
    }

    pub fn report(&self) -> Value {
        let mut phases = json!({});
        for phase in PHASES {
            let selected = self
                .frames
                .iter()
                .filter(|f| f.phase == phase)
                .collect::<Vec<_>>();
            let stats =
                |field: fn(&Frame) -> f64| distribution(selected.iter().copied().map(field));
            phases[phase] = json!({
                "submitted_frames": selected.len(),
                "submitted_fps": selected.len() as f64/self.duration,
                "cpu_work_ms": stats(|f|f.cpu_work_ms),
                "cpu_total_with_acquire_wait_ms": stats(|f|f.cpu_total_ms),
                "cpu_encode_submit_ms": stats(|f|f.render_submit_ms),
                "post_submit_maintenance_ms": stats(|f|f.maintenance_ms),
                "acquire_wait_ms": stats(|f|f.acquire_wait_ms),
                "cpu_work_over_budget": selected.iter().filter(|f|f.cpu_work_ms>BUDGET_MS).count(),
            });
        }
        json!({"metadata": self.metadata, "phases": phases})
    }
}

struct Timing {
    start: f64,
    end: f64,
    span_ms: f64,
    busy_ms: f64,
}

impl Timing {
    /// Overlapping GPU passes belong to the same native frame. Count their
    /// union for total work, and keep the span separately for queueing gaps.
    fn gpu(intervals: &[(i64, i64)]) -> Self {
        let mut intervals = intervals.to_vec();
        intervals.sort_unstable();
        let start = intervals[0].0;
        let (mut total, mut end) = (0.0, start);
        for (a, b) in intervals {
            total += b.saturating_sub(a.max(end)).max(0) as f64;
            end = end.max(b);
        }
        Self {
            start: start as f64 / 1e9,
            end: end as f64 / 1e9,
            span_ms: end.saturating_sub(start) as f64 / 1e6,
            busy_ms: total / 1e6,
        }
    }
}

struct Session<'a> {
    cpu: BTreeMap<u64, &'a Frame>,
    gpu: BTreeMap<u64, Timing>,
    offset: f64,
    hz: Option<f64>,
    trace: &'a Trace,
}

fn fraction(n: usize, total: usize) -> f64 {
    n as f64 / total.max(1) as f64
}
fn representative(coverage: f64) -> bool {
    0.95 < coverage && coverage < 1.05
}

impl Session<'_> {
    fn explain_miss(&self, event: &mut Value, attributed: bool) {
        let id = |field: &str| event[field].as_u64().filter(|_| attributed);
        let (previous, current) = (id("previous_surface_frame"), id("surface_frame"));
        event["previous_native_frame"] = json!(previous);
        event["native_frame"] = json!(current);
        let (Some(previous), Some(current)) = (previous, current) else {
            return;
        };
        let low = previous.saturating_sub(1).max(1);
        let high = current.saturating_add(1);
        let mut nearby = Vec::new();
        if low <= high {
            for (&native, f) in self.cpu.range(low..=high) {
                let gpu = self.gpu.get(&native);
                nearby.push(json!({
                    "native_frame": native, "frame_start_seconds": f.start().map(|t|self.offset+t),
                    "cpu_work_ms": f.cpu_work_ms, "acquire_wait_ms": f.acquire_wait_ms,
                    "view_ms": f.view_ms, "layout_ms": f.layout_ms,
                    "gpu_start_seconds": gpu.map(|g|g.start), "gpu_end_seconds": gpu.map(|g|g.end),
                }));
            }
        }
        event["nearby_frames"] = Value::Array(nearby);
    }

    fn phase(&self, phase: &str, low: f64, high: f64) -> Value {
        let window = low..=high;
        let duration = high - low;
        let in_window = |s: &&Presentation| window.contains(&s.at);
        let coverage = |events: &[&Presentation]| {
            sum(events.iter().map(|e| e.duration_ms)) / 1000.0 / duration
        };
        let trace = self.trace;
        let direct = trace.direct.iter().filter(in_window).collect::<Vec<_>>();
        let mut labels = cadence(&direct, &trace.vsync, self.hz);
        labels["measurement_scope"] = json!(
            "client-labelled surface changes; excludes content updates inside retained intervals"
        );
        labels["observed_surface_coverage"] = json!(coverage(&direct));
        labels["cadence_is_representative"] = json!(representative(coverage(&direct)));

        // App versions, not compositor buffer rotations, are updates.
        let attributed = !trace.resolved.is_empty();
        let visible = if attributed {
            trace.resolved.iter().filter(in_window).collect()
        } else {
            direct
        };
        let mut shown = visible.clone();
        shown.dedup_by_key(|s| s.frame);
        let span = shown
            .first()
            .zip(shown.last())
            .map_or(0.0, |(a, b)| (b.at - a.at) / duration);
        let mut result = cadence(&shown, &trace.vsync, self.hz);
        if let Some(events) = result["missed_presentations"].as_array_mut() {
            for event in events {
                self.explain_miss(event, attributed);
            }
        }
        let mut frame_latency = Vec::new();
        let mut gpu_to_display = Vec::new();
        let mut regressions = 0;
        if attributed {
            for s in &shown {
                if let Some(start) = self.cpu.get(&s.frame).and_then(|f| f.start()) {
                    frame_latency.push(1000.0 * (s.at - self.offset - start));
                }
                if let Some(gpu) = self.gpu.get(&s.frame) {
                    gpu_to_display.push(1000.0 * (s.at - gpu.end));
                }
            }
            regressions = shown.windows(2).filter(|s| s[1].frame < s[0].frame).count();
        }
        let mut spans = Vec::new();
        let mut busy = Vec::new();
        let mut work = Vec::new();
        let mut completion = Vec::new();
        for (id, gpu) in &self.gpu {
            if !window.contains(&gpu.start) {
                continue;
            }
            spans.push(gpu.span_ms);
            busy.push(gpu.busy_ms);
            if let Some(f) = self.cpu.get(id).filter(|f| f.phase == phase) {
                work.push(f.cpu_work_ms + gpu.busy_ms);
                if let Some(start) = f.start() {
                    completion.push(1000.0 * (gpu.end - self.offset - start));
                }
            }
        }
        let metal = shown
            .iter()
            .filter_map(|s| s.latency_ms)
            .collect::<Vec<_>>();
        let extra = json!({
            "observed_surface_coverage": coverage(&visible),
            "presentation_span_coverage": span,
            "cadence_is_representative": representative(coverage(&visible)),
            "surface_attribution": if attributed {"GPU texture writes and compositor reads"}else{"direct client labels; GPU/frame correlation unavailable"},
            "direct_client_label_observation": labels,
            "compositor_ambiguous_source_groups": trace.ambiguous,
            "scanout_sampling": "surface intervals subdivided at recorded hardware VSYNC pulses",
            "repeated_app_scanouts": visible.len()-shown.len(),
            "source_frame_regressions": regressions,
            "displayed_frames": shown.len(),
            "owned_surface_interval_ms": distribution(visible.iter().map(|s|s.duration_ms)),
            "gpu_execution_span_ms": distribution(spans),
            "gpu_busy_union_ms": distribution(busy),
            "gpu_timing_scope": "native-labelled command buffers; includes labelled blur passes, excludes unlabelled staging uploads",
            "frame_correlation_coverage": fraction(frame_latency.len(),shown.len()),
            "frame_start_to_display_ms": distribution(frame_latency),
            "gpu_completion_to_display_ms": distribution(gpu_to_display),
            "frame_start_to_gpu_completion_ms": distribution(completion),
            "cpu_and_gpu_work_over_budget": work.iter().filter(|&&v|v>BUDGET_MS).count(),
            "cpu_and_gpu_work_sum_ms": distribution(work),
            "metal_latency_coverage": fraction(metal.len(),shown.len()),
            "metal_cpu_to_display_latency_ms": distribution(metal),
            "window_trace_seconds": [low,high]
        });
        if let Value::Object(extra) = extra {
            result.as_object_mut().unwrap().extend(extra);
        }
        result
    }
}

pub(super) fn report(cpu: &Cpu, trace: &Trace) -> Result<Value> {
    let session = Session {
        offset: cpu.metadata["start_unix_seconds"]
            .as_f64()
            .context("missing benchmark start time")?
            - trace.start,
        cpu: cpu.frames.iter().map(|f| (f.frame, f)).collect(),
        gpu: trace
            .gpu
            .iter()
            .map(|(&id, passes)| (id, Timing::gpu(passes)))
            .collect(),
        hz: cpu.metadata["display_reported_hz"].as_f64(),
        trace,
    };
    let mut display = json!({});
    for phase in PHASES {
        // Exclude transition boundaries, including queued frames.
        let times = cpu
            .frames
            .iter()
            .filter(|f| f.phase == phase)
            .map(|f| f.elapsed_ms / 1000.0);
        let low = session.offset + times.clone().fold(f64::INFINITY, f64::min) + 0.2;
        let high = session.offset + times.fold(f64::NEG_INFINITY, f64::max) - 0.2;
        ensure!(high > low, "no sustained {phase} workload in frames.csv");
        display[phase] = session.phase(phase, low, high);
    }
    Ok(json!({"target_pid": trace.pid, "native_cpu": cpu.report(), "physical_display": display}))
}

#[test]
fn overlapping_gpu_work_is_counted_once() {
    let t = Timing::gpu(&[
        (2_000_000, 5_000_000),
        (0, 3_000_000),
        (6_000_000, 7_000_000),
    ]);
    assert_eq!(t.span_ms, 7.0);
    assert_eq!(t.busy_ms, 6.0);
}
