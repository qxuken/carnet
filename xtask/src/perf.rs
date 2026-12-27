//! Native benchmark analysis. CPU samples, GPU commands and physical
//! presentations come from distinct clocks and have different frame IDs.
mod cadence;
mod record;
mod summary;
mod trace;

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

const BUDGET_MS: f64 = 1000.0 / 120.0;
const PHASES: [&str; 2] = ["scrolling", "typing"];
const MODES: [&str; 3] = ["page", "window", "scroll"];

#[derive(Subcommand)]
pub enum Task {
    /// Record one native benchmark with macOS Instruments and analyze it.
    Record {
        note: PathBuf,
        output: PathBuf,
        #[arg(default_value = "window", value_parser = MODES)]
        mode: String,
        /// Seconds per workload.
        #[arg(default_value_t = 10.0)]
        seconds: f64,
        /// Defaults to target/release/carnet.
        binary: Option<PathBuf>,
    },
    /// Summarize validated-MODE and gpu-MODE directories, or one capture.
    Analyze {
        root: PathBuf,
        #[arg(long)]
        single_case: bool,
        #[command(flatten)]
        limits: Limits,
    },
}

#[derive(Default, Args)]
pub struct Limits {
    /// Maximum p95 Metal CPU-to-display counter.
    #[arg(long, requires = "single_case")]
    pub max_latency_ms: Option<f64>,
    /// Require verified 120 Hz and no source frame regressions.
    #[arg(long, requires = "single_case")]
    pub max_missed_refreshes: Option<u64>,
    /// Maximum p95 frame-start to display latency. Requires tagged GPU commands.
    #[arg(long, requires = "single_case")]
    pub max_frame_latency_ms: Option<f64>,
}

pub fn run(task: Task) -> Result<()> {
    match task {
        Task::Record {
            note,
            output,
            mode,
            seconds,
            binary,
        } => {
            let binary = match binary {
                Some(path) => path,
                None => crate::workspace()?.target.join("release/carnet"),
            };
            record::capture(&note, &output, &mode, seconds, &binary)?;
            analyze(&output, Some(&Limits::default()))
        }
        Task::Analyze {
            root,
            single_case,
            limits,
        } => analyze(&root, single_case.then_some(&limits)),
    }
}

fn has_trace(folder: &Path) -> bool {
    ["metal-data.xml", "metal-data.xml.gz"]
        .iter()
        .any(|file| folder.join(file).exists())
}

/// Build one summary without running xctrace. Useful for inspecting existing
/// captures on hosts without Instruments.
pub fn single_case(folder: &Path) -> Result<Value> {
    let cpu = summary::Cpu::read(folder)?;
    let trace = trace::read(
        folder,
        cpu.metadata["native_window_id"].as_u64().unwrap_or(0),
    )?;
    summary::report(&cpu, &trace).with_context(|| format!("analyzing {}", folder.display()))
}

/// Build a multi-mode report in memory, including CPU-only runs and any
/// separately recorded focused window. No files are created or changed.
pub fn comparison(root: &Path) -> Result<Value> {
    let mut report = json!({"refresh_hz": 120, "frame_budget_ms": BUDGET_MS, "modes": {}});
    for mode in MODES {
        let mut entry = json!({});
        let cpu = root.join(format!("validated-{mode}"));
        if cpu.join("metadata.json").exists() {
            entry["uninstrumented_native"] = summary::Cpu::read(&cpu)?.report();
        }
        let gpu = root.join(format!("gpu-{mode}"));
        if has_trace(&gpu) {
            entry["metal_trace"] = single_case(&gpu)?;
        }
        report["modes"][mode] = entry;
    }
    let focused = root.join("focused-window");
    if has_trace(&focused) {
        report["focused_window_validation"] = single_case(&focused)?;
    }
    Ok(report)
}

fn analyze(root: &Path, single: Option<&Limits>) -> Result<()> {
    let report = if single.is_some() {
        single_case(root)?
    } else {
        comparison(root)?
    };
    let target = root.join("summary.json");
    fs::write(&target, format!("{report:#}\n"))
        .with_context(|| format!("writing {}", target.display()))?;
    if let Some(limits) = single {
        for phase in PHASES {
            limits.print_phase(phase, &report["physical_display"][phase]);
        }
    }
    println!("{}", target.display());
    ensure!(
        single.is_none_or(|limits| limits.accepts(&report)),
        "insufficient physical display coverage or exceeded performance limits"
    );
    Ok(())
}

impl Limits {
    /// Check a complete single-case report without writing files or printing.
    /// Both workloads must pass, even when no optional limits were specified.
    pub fn accepts(&self, report: &Value) -> bool {
        PHASES
            .iter()
            .all(|phase| self.accepts_phase(&report["physical_display"][*phase]))
    }

    fn refresh_verified(r: &Value) -> bool {
        r["hardware_refresh_hz"]
            .as_f64()
            .is_some_and(|hz| (hz - 120.0).abs() < 0.5)
            && r["presentation_span_coverage"]
                .as_f64()
                .is_some_and(|span| span >= 0.95)
    }

    fn print_phase(&self, phase: &str, r: &Value) {
        let latency = &r["metal_cpu_to_display_latency_ms"];
        let actual = &r["frame_start_to_display_ms"];
        let representative = r["cadence_is_representative"] == true;
        let fmt = |v: &Value| {
            v.as_f64()
                .filter(|_| representative)
                .map(|n| format!("{n:.3}"))
                .unwrap_or_else(|| "unavailable".into())
        };
        let missed = r["missed_refresh_slots"].as_u64().unwrap_or_default();
        println!(
            "{phase} FPS {} latency p95 ms {} missed refreshes {} coverage {:.3}",
            fmt(&r["displayed_fps"]),
            fmt(&latency["p95"]),
            if representative {
                missed.to_string()
            } else {
                "unavailable".into()
            },
            r["observed_surface_coverage"].as_f64().unwrap_or_default()
        );
        if !representative {
            let direct = &r["direct_client_label_observation"];
            println!("  insufficient scanout coverage; raw JSON cadence is diagnostic");
            println!(
                "  direct client-label changes: FPS {:.3} missed refreshes {} coverage {:.3} (excludes retained-surface updates)",
                direct["displayed_fps"].as_f64().unwrap_or_default(),
                direct["missed_refresh_slots"],
                direct["observed_surface_coverage"]
                    .as_f64()
                    .unwrap_or_default()
            );
        }
        let correlation = r["frame_correlation_coverage"].as_f64().unwrap_or_default();
        if let Some(p95) = actual["p95"].as_f64() {
            let scope = if representative {
                ""
            } else {
                "observed subset "
            };
            println!(
                "  {scope}frame start to display p95 ms {p95:.3} correlation coverage {correlation:.3}"
            );
        }
        if self.max_missed_refreshes.is_some() && !Self::refresh_verified(r) {
            println!(
                "  refresh gate requires measured 120 Hz hardware timing across the sustained workload"
            );
        }
    }

    fn accepts_phase(&self, r: &Value) -> bool {
        let mut passed = r["cadence_is_representative"] == true;
        if let Some(max) = self.max_latency_ms {
            passed &= r["metal_cpu_to_display_latency_ms"]["p95"]
                .as_f64()
                .is_some_and(|t| t <= max)
                && r["metal_latency_coverage"]
                    .as_f64()
                    .is_some_and(|c| c >= 0.95);
        }
        if let Some(max) = self.max_missed_refreshes {
            passed &= Self::refresh_verified(r)
                && r["missed_refresh_slots"]
                    .as_u64()
                    .is_some_and(|missed| missed <= max)
                && r["source_frame_regressions"] == 0;
        }
        if let Some(max) = self.max_frame_latency_ms {
            let actual = &r["frame_start_to_display_ms"];
            passed &= actual["p50"].as_f64().is_some_and(|t| t > 0.0)
                && actual["p95"].as_f64().is_some_and(|t| t <= max)
                && r["frame_correlation_coverage"]
                    .as_f64()
                    .is_some_and(|c| c >= 0.95);
        }
        passed
    }
}

#[cfg(test)]
mod tests;
