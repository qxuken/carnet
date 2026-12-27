use super::*;
use cadence::{CommandBuffer, Presentation, Pulses, cadence, resolve, sample};
use flate2::{Compression, write::GzEncoder};
use std::io::Write;

fn times(fps: u32) -> Vec<f64> {
    (0..=fps).map(|n| f64::from(n) / f64::from(fps)).collect()
}
fn at(t: f64, frame: u64) -> Presentation {
    Presentation {
        at: t,
        frame,
        duration_ms: BUDGET_MS,
        display: "panel".into(),
        ..Default::default()
    }
}
fn events(ts: &[f64]) -> Vec<Presentation> {
    ts.iter()
        .map(|&t| at(t, (t * 120.0).round() as u64 + 100))
        .collect()
}
fn measure(ts: &[f64], pulses: Pulses) -> Value {
    cadence(&events(ts).iter().collect::<Vec<_>>(), &pulses, None)
}
fn panel(times: Vec<f64>) -> Pulses {
    Pulses::from([("panel".into(), times)])
}
fn close(actual: &Value, expected: f64) {
    assert!(
        (actual.as_f64().unwrap() - expected).abs() < 1e-6,
        "{actual} vs {expected}"
    );
}

#[test]
fn pulses_only_at_edges_do_not_establish_refresh() {
    let t = (0..=1200).map(|n| f64::from(n) / 120.0).collect::<Vec<_>>();
    let edges = [&t[..3], &t[1198..]].concat();
    assert!(measure(&t, panel(edges))["hardware_refresh_hz"].is_null());
}

#[test]
fn sixty_hz_hardware_does_not_count_as_misses() {
    let r = measure(&times(60), panel(times(60)));
    close(&r["hardware_refresh_hz"], 60.0);
    assert_eq!(r["missed_refresh_slots"], 0);
}

#[test]
fn slower_presentations_accumulate_misses() {
    for fps in [90, 100] {
        assert_eq!(
            measure(&times(fps), Pulses::new())["missed_refresh_slots"],
            120 - fps
        );
    }
}

#[test]
fn every_refresh() {
    let r = measure(&times(120), Pulses::new());
    close(&r["displayed_fps"], 120.0);
    assert_eq!(r["missed_refresh_slots"], 0);
}

#[test]
fn gap_in_ownership_loses_a_refresh() {
    let r = measure(&[0.0, 1.0 / 120.0, 3.0 / 120.0, 4.0 / 120.0], Pulses::new());
    close(&r["displayed_fps"], 90.0);
    assert_eq!(r["missed_refresh_slots"], 1);
    close(&r["missed_refresh_percent"], 25.0);
    close(&r["displayed_frame_interval_ms"]["maximum"], 1000.0 / 60.0);
}

#[test]
fn export_order_and_small_timestamp_jitter() {
    let r = measure(&[0.025, 0.0, 0.008336, 0.016665], Pulses::new());
    close(&r["displayed_fps"], 120.0);
    assert_eq!(r["missed_refresh_slots"], 0);
}

#[test]
fn one_presentation_cannot_establish_cadence() {
    assert!(measure(&[1.0], Pulses::new())["displayed_fps"].is_null());
}

#[test]
fn missing_refresh_retains_neighbor_frames() {
    let r = measure(&[4.0 / 120.0, 0.0, 1.0 / 120.0, 3.0 / 120.0], Pulses::new());
    let events = r["missed_presentations"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["previous_surface_frame"], 101);
    assert_eq!(events[0]["surface_frame"], 103);
    assert_eq!(events[0]["missed_slots"], 1);
    close(&events[0]["interval_ms"], 1000.0 / 60.0);
}

#[test]
fn pulses_distinguish_app_miss_from_display_pause() {
    let mut pulses = panel(vec![0.0, 1.0 / 120.0, 2.0 / 120.0, 4.0 / 120.0]);
    pulses.insert("elsewhere".into(), vec![3.0 / 120.0]);
    let r = measure(&[0.0, 2.0 / 120.0, 4.0 / 120.0], pulses);
    let events = &r["missed_presentations"];
    assert_eq!(
        events[0]["intervening_hardware_vsync_seconds"],
        json!([1.0 / 120.0])
    );
    assert_eq!(events[1]["intervening_hardware_vsync_seconds"], json!([]));
}

#[test]
fn missing_trace_does_not_imply_absent_refresh() {
    let r = measure(&[0.0, 2.0 / 120.0], Pulses::new());
    assert!(r["missed_presentations"][0]["intervening_hardware_vsync_seconds"].is_null());
}

fn copy(read: f64, to: u64, end: f64) -> CommandBuffer {
    CommandBuffer {
        reads: [(1, read)].into(),
        writes: [(to, end)].into(),
    }
}

#[test]
fn retained_surface_can_show_different_frames() {
    let pulses = times(120)[..4].to_vec();
    let retained = Presentation {
        duration_ms: 25.0,
        latency_ms: Some(6.0),
        ..at(0.0, 9)
    };
    let samples = sample(&[retained], &panel(pulses.clone()));
    assert_eq!(
        samples.iter().map(|s| s.at).collect::<Vec<_>>(),
        pulses[..3]
    );
    close(
        &json!(samples.iter().map(|s| s.duration_ms).sum::<f64>()),
        25.0,
    );
    assert_eq!(
        samples
            .iter()
            .filter_map(|s| s.latency_ms)
            .collect::<Vec<_>>(),
        vec![6.0]
    );
    let writes = [(1, -0.005, 10), (1, 0.005, 11), (1, 0.013, 12)];
    let mut commands = [
        copy(-0.003, 9, -0.002),
        copy(0.006, 9, 0.007),
        copy(0.014, 9, 0.015),
    ];
    let (shown, _) = resolve(&samples, &writes, &mut commands);
    assert_eq!(
        shown.iter().map(|s| s.frame).collect::<Vec<_>>(),
        [10, 11, 12]
    );
    close(
        &cadence(&shown.iter().collect::<Vec<_>>(), &Pulses::new(), None)["displayed_fps"],
        120.0,
    );
}

#[test]
fn normal_boundaries_do_not_duplicate_hardware_pulses() {
    let shown = events(&[0.0000004, 1.0 / 120.0 + 0.0000004, 2.0 / 120.0 + 0.0000004]);
    assert_eq!(sample(&shown, &panel(times(120))), shown);
    assert_eq!(sample(&shown, &Pulses::new()), shown);
}

#[test]
fn compositor_freezes_the_sampled_version() {
    let (shown, ambiguous) = resolve(
        &[at(0.008, 9)],
        &[(1, 0.001, 10), (1, 0.007, 11)],
        &mut [copy(0.003, 9, 0.005)],
    );
    assert_eq!(ambiguous, 0);
    assert_eq!(shown[0].frame, 10);
}

#[test]
fn buffer_rotation_does_not_invent_app_updates() {
    let (shown, _) = resolve(
        &[at(0.008, 8), at(0.016, 9)],
        &[(1, 0.001, 10)],
        &mut [copy(0.002, 8, 0.003), copy(0.010, 9, 0.011)],
    );
    assert_eq!(shown.iter().map(|s| s.frame).collect::<Vec<_>>(), [10, 10]);
}

#[test]
fn ambiguous_versions_are_unknown() {
    let mut command = copy(0.002, 9, 0.003);
    command.reads.insert(2, 0.002);
    let (shown, ambiguous) = resolve(
        &[at(0.008, 9)],
        &[(1, 0.001, 10), (2, 0.001, 11)],
        &mut [command],
    );
    assert!(shown.is_empty());
    assert_eq!(ambiguous, 1);
}

// Two compositor command buffers in one GPU frame, with blank hardware
// frame counters on the app commands and a reference to a shared pid.
fn fixture(folder: &Path) -> Result<()> {
    fs::write(
        folder.join("metadata.json"),
        json!({
            "start_unix_seconds": 1793923200.0, "duration_per_phase_seconds": 0.5, "native_window_id": 0
        })
        .to_string(),
    )?;
    fs::write(
        folder.join("metal-toc.xml"),
        r#"<trace-toc><run><info><target><process pid="99"/></target>
        <summary><start-date>2026-11-06T00:00:00+00:00</start-date></summary></info><data>
        <table schema="metal-gpu-intervals"/><table schema="displayed-surfaces-interval"/>
        </data></run></trace-toc>"#,
    )?;
    let mut csv = String::from(
        "frame,phase,elapsed_ms,frame_started_ms,cpu_work_ms,cpu_total_ms,render_submit_ms,acquire_wait_ms,view_ms,layout_ms\n",
    );
    let mut gpu = String::new();
    let mut shown = String::new();
    for (base, phase, first) in [(1, "scrolling", 1), (2, "typing", 5)] {
        for (i, offset) in [0.0, 210.0, 218.333333, 500.0].iter().enumerate() {
            let ms = f64::from(base) * 1000.0 + offset;
            csv += &format!("{},{phase},{ms},{ms},1,1,0,0,0,0\n", first + i);
        }
        for i in 0..2 {
            let native = first + i + 1;
            let t = i64::from(base) * 1_000_000_000 + 212_000_000 + i as i64 * 8_333_333;
            let surface = 9 + i;
            gpu += &format!(
                r#"<row><c>{t}</c><c>1000000</c><c/><c/><c/><c/>
                <c fmt="kui.window.0.frame.{native}:root"/><c/><c/><c/>
                <c><pid ref="client"/></c><c/><c/><c fmt="Write Surface: 1(2200×1480:ARGB)"/></row>
                <row><c>{}</c><c>1000000</c><c/><c>{}</c><c/><c/><c/><c/><c/><c/>
                <c fmt="WindowServer (10)"/><c/><c/><c fmt="Read Surface: 1(2200×1480:ARGB) Write Surface: {surface}(3456×2234:ARGB)"/>
                <c/><c>{base}{i}</c></row>"#,
                t + 2_000_000,
                base + 40
            );
            shown += &format!(
                r#"<row><c>{}</c><c>8333333</c><c>10000000</c><c fmt="Built-In Display 1"/>
                <c/><c/><c/><c/><c/><c fmt="Surface {surface}"/></row>"#,
                t + 8_000_000
            );
        }
    }
    fs::write(folder.join("frames.csv"), csv)?;
    fs::write(
        folder.join("metal-data.xml"),
        format!(
            r#"<trace-query-result><pid id="client">99</pid>
        <node xpath="/trace-toc/run/data/table[1]">{gpu}</node>
        <node xpath="/trace-toc/run/data/table[2]">{shown}</node></trace-query-result>"#
        ),
    )?;
    Ok(())
}

#[test]
fn missing_gpu_counter_and_shared_compositor_frame() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let folder = dir.path();
    fixture(folder)?;
    let report = single_case(folder)?;
    for phase in PHASES {
        let actual = &report["physical_display"][phase];
        assert_eq!(actual["displayed_frames"], 2);
        close(&actual["frame_correlation_coverage"], 1.0);
        assert_eq!(actual["gpu_busy_union_ms"]["count"], 2);
    }
    // Failed coverage still leaves a diagnostic report.
    assert!(analyze(folder, Some(&Limits::default())).is_err());
    assert!(folder.join("summary.json").exists());
    let mut gzip = GzEncoder::new(
        fs::File::create(folder.join("metal-data.xml.gz"))?,
        Compression::default(),
    );
    let xml = folder.join("metal-data.xml");
    gzip.write_all(&fs::read(&xml)?)?;
    gzip.finish()?;
    fs::remove_file(xml)?;
    assert_eq!(report, single_case(folder)?);
    Ok(())
}

#[test]
fn limits_require_actual_hardware_and_enough_correlation() {
    let limits = Limits {
        max_latency_ms: Some(15.0),
        max_frame_latency_ms: Some(20.0),
        max_missed_refreshes: Some(0),
    };
    let valid = json!({
        "cadence_is_representative": true, "hardware_refresh_hz": 120.0, "presentation_span_coverage": 1.0,
        "source_frame_regressions": 0, "missed_refresh_slots": 0, "metal_latency_coverage": 0.99,
        "metal_cpu_to_display_latency_ms": {"p95": 12.0}, "frame_correlation_coverage": 0.95,
        "frame_start_to_display_ms": {"p50": 4.0, "p95": 15.0}
    });
    let report = json!({"physical_display": {"typing": valid, "scrolling": valid}});
    assert!(limits.accepts(&report));
    assert!(!limits.accepts(&json!({"physical_display": {"typing": valid}})));
    for (key, v) in [
        ("hardware_refresh_hz", json!(60)),
        ("source_frame_regressions", json!(1)),
        ("frame_correlation_coverage", json!(0.94)),
        ("metal_latency_coverage", json!(0.94)),
        ("missed_refresh_slots", json!(1)),
        ("missed_refresh_slots", Value::Null),
        ("presentation_span_coverage", json!(0.94)),
    ] {
        for phase in PHASES {
            let mut invalid = report.clone();
            invalid["physical_display"][phase][key] = v.clone();
            assert!(!limits.accepts(&invalid));
        }
    }
}

#[test]
fn record_preserves_existing_capture() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.trace");
    fs::write(&path, "untouched").unwrap();
    let err =
        record::capture(&path, &dir.path().join("existing"), "scroll", 2.0, &path).unwrap_err();
    assert!(err.to_string().contains("already exists"));
    assert_eq!(fs::read_to_string(path).unwrap(), "untouched");
}

#[test]
fn comparison_separates_uninstrumented_and_display_only_captures() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let cpu = root.join("validated-page");
    let gpu = root.join("gpu-window");
    for path in [&cpu, &gpu] {
        fs::create_dir(path)?;
        fixture(path)?;
    }
    fs::write(
        gpu.join("metal-data.xml"),
        r#"<trace-query-result>
        <node xpath="/trace-toc/run/data/table[2]">
        <row><c>1210000000</c><c>10000000</c><c/><c fmt="Panel"/><c/><c/><c/><c/><c/>
            <c fmt="Surface 2 Carnet (99):Frame 1,000:Surface"/></row>
        <row><c>1226666667</c><c>10000000</c><c/><c fmt="Panel"/><c/><c/><c/><c/><c/>
            <c fmt="Surface 2 Carnet (99):Frame 1,001:Surface"/></row>
        </node></trace-query-result>"#,
    )?;
    let report = comparison(root)?;
    let modes = &report["modes"];
    assert_eq!(modes["scroll"], json!({}));
    assert_eq!(
        modes["page"]["uninstrumented_native"]["phases"]["typing"]["submitted_frames"],
        4
    );
    let observed = &modes["window"]["metal_trace"]["physical_display"]["scrolling"];
    let miss = &observed["missed_presentations"][0];
    assert_eq!(miss["previous_surface_frame"], 1000);
    assert_eq!(miss["surface_frame"], 1001);
    assert!(miss["native_frame"].is_null());
    assert!(observed["frame_start_to_display_ms"].is_null());
    close(&observed["frame_correlation_coverage"], 0.0);
    Ok(())
}
