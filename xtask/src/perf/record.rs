//! Run serially, with no other benchmarks or builds during capture.
use anyhow::{Context, Result, ensure};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File},
    io,
    path::Path,
    process::Command,
};

use crate::process::CommandExt;

const TABLES: &str = r#"/trace-toc/run[@number="1"]/data/table[@schema="metal-gpu-intervals" or @schema="displayed-surfaces-interval" or @schema="display-vsyncs-interval"]"#;

fn hash(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn options() -> Vec<String> {
    let mut options = vec!["record".to_owned()];
    if env::var("CARNET_GPU_DISPLAY_ONLY").as_deref() == Ok("1") {
        options.extend(["--instrument", "GPU", "--instrument", "Display"].map(str::to_owned));
    } else if env::var("CARNET_PRESENTATION_ONLY").as_deref() == Ok("1") {
        options.extend(["--instrument", "Display"].map(str::to_owned));
    } else {
        options.push("--template".into());
        options.push(
            env::var("CARNET_METAL_TEMPLATE")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Metal System Trace".into()),
        );
    }
    for key in [
        "KUI_FRAME_LATENCY",
        "KUI_FRAME_PACING",
        "KUI_WINDOW_AT",
        "KUI_SPECIALIZE",
        "KUI_ACQUIRE_THREAD",
        "CARNET_PERF_WINDOW",
        "CARNET_PERF_SPELLCHECK",
        "CARNET_PERF_TYPING",
    ] {
        if let Ok(value) = env::var(key) {
            options.extend(["--env".into(), format!("{key}={value}")]);
        }
    }
    options
}

pub(super) fn capture(
    note: &Path,
    output: &Path,
    mode: &str,
    seconds: f64,
    binary: &Path,
) -> Result<()> {
    ensure!(
        (1.0..=120.0).contains(&seconds),
        "seconds must be between 1 and 120"
    );
    let output = std::path::absolute(output)?;
    let trace = output.with_added_extension("trace");
    ensure!(
        !trace.try_exists()? && !output.try_exists()?,
        "Output already exists: {}",
        output.display()
    );
    let note = note.canonicalize().context("opening benchmark note")?;
    let binary = binary.canonicalize().context("opening Carnet binary")?;
    let options = options();
    let recording = json!({
        "binary": binary,
        "binary_sha256": hash(&binary)?,
        "source_sha256": hash(&note)?,
        "xctrace_options": options,
    });
    fs::create_dir_all(output.parent().context("invalid output directory")?)?;
    fs::create_dir(&output)?;
    fs::write(
        output.join("recording.json"),
        serde_json::to_vec_pretty(&recording)?,
    )?;
    Command::new("system_profiler")
        .arg("SPDisplaysDataType")
        .stdout(File::create_new(output.join("displays.txt"))?)
        .run()?;
    Command::new("pmset")
        .args(["-g", "batt"])
        .stdout(File::create_new(output.join("power.txt"))?)
        .run()?;
    let log = output.join("xctrace.log");
    let logs = File::create_new(&log)?;
    let app_log = output.join("app.log");
    let result = Command::new("xcrun")
        .arg("xctrace")
        .args(&options)
        .arg("--output")
        .arg(&trace)
        .arg("--time-limit")
        .arg(format!("{}s", 2.0 * seconds + 10.0))
        .arg("--target-stdout")
        .arg(&app_log)
        .args(["--launch", "--"])
        .arg(binary)
        .arg("--native-perf")
        .arg(note)
        .arg(&output)
        .arg(mode)
        .arg(seconds.to_string())
        .stdout(logs.try_clone()?)
        .stderr(logs)
        .run();
    if !output.join("metadata.json").exists() {
        if let Ok(text) = fs::read_to_string(app_log) {
            eprintln!("{text}");
        }
        anyhow::bail!("Carnet did not write metadata.json. See {}", log.display());
    }
    result.with_context(|| format!("see {}", log.display()))?;
    for (opts, file) in [
        (&["--toc"][..], "metal-toc.xml"),
        (&["--xpath", TABLES][..], "metal-data.xml"),
    ] {
        Command::new("xcrun")
            .args(["xctrace", "export", "--input"])
            .arg(&trace)
            .args(opts)
            .arg("--output")
            .arg(output.join(file))
            .run()?;
    }
    Ok(())
}
