//! The native editor workload on a fixed clock without a window.
//! Count only this thread, with the counter off during setup and validation.
use super::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Meter;
#[global_allocator]
static METER: Meter = Meter;
thread_local! {
    static COUNTS: Cell<Option<(usize,usize)>> = const { Cell::new(None) };
}

fn count(size: usize) {
    let _ = COUNTS.try_with(|cell| {
        if let Some((requests, bytes)) = cell.get() {
            cell.set(Some((requests.wrapping_add(1), bytes.wrapping_add(size))));
        }
    });
}

// SAFETY: Counting uses only constant-initialized TLS. Forward each operation
// unmodified to System, including the original layout for realloc and free.
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn fixture(tables: usize) -> String {
    let mut source = String::from("# Display audit\n");
    for i in 0..tables {
        writeln!(source, "\n## Project {i}\n\nThis is a **short note** with several words and a [link](https://example.org). A second sentence wraps the paragraph when space is tight.\n\n| Item | Progress | Owner | Detail |\n| --- | --- | --- | --- |").unwrap();
        for j in 0..10 {
            writeln!(
                source,
                "| Task {i}-{j} | {}% | Editor | A short note about item {j}. |",
                j * 10
            )
            .unwrap();
        }
    }
    source
}

struct Sample {
    phase: &'static str,
    ns: u128,
    requests: usize,
    bytes: usize,
}

fn measure(phase: &'static str, run: impl FnOnce()) -> Sample {
    let start = Instant::now();
    COUNTS.set(Some((0, 0)));
    run();
    let (requests, bytes) = COUNTS.take().unwrap();
    Sample {
        phase,
        ns: start.elapsed().as_nanos(),
        requests,
        bytes,
    }
}

// Drive formats every event into a test log. Use the same frame passes
// directly so measuring layout notifications excludes formatting them.
fn frame(app: &mut Carnet, core: &mut Core) {
    app.before_frame(core);
    core.build_settled(kui_native::Size::new(1100., 740.), 2., None, |ui| {
        app.view(ui)
    });
    let _ = core.output();
    for event in core.take_pending_events() {
        app.on_event_with(event, core);
    }
}

fn exercise(source: &str, target: &str, cycles: usize) -> Vec<Sample> {
    let tmp = tempfile::tempdir().unwrap();
    let store =
        Store::open_with(tmp.path().join("notes"), Some(tmp.path().join("replica"))).unwrap();
    let settings = Settings {
        table_width: crate::settings::TableWidth::Window,
        spellcheck: false,
        check_updates: false,
        ..Settings::default()
    };
    let mut app = Carnet::with_settings(store, settings);
    app.updates = crate::update::Updates::with(None);
    load_note(&mut app, source);
    let slot = typing_slot(&app, target).unwrap();
    let original = page::text(app.doc(), slot).to_owned();
    let mut core = Core::new();
    core.set_platform(kui_native::Platform::current());
    core.set_diagnostics(false);
    core.set_inspect(false);
    const STEP: f64 = 1. / 120.;
    let mut samples = Vec::new();
    for _ in 0..8 {
        core.set_time(core.now() + STEP);
        frame(&mut app, &mut core);
    }
    let pane = app.page_rect.expect("page laid out");
    let scroll = app.scroll_key.unwrap();
    let geometry = core.scroll_geometry(scroll).unwrap();
    if geometry.max_offset.y > 0. {
        dispatch(
            &mut app,
            &mut core,
            InputEvent::CursorMoved(Vec2::new(pane.x + 28., pane.y + pane.h / 2.)),
        );
        let delta = -geometry.max_offset.y / 600.;
        for _ in 0..cycles * CYCLE {
            core.set_time(core.now() + STEP);
            samples.push(measure("scroll", || {
                dispatch(
                    &mut app,
                    &mut core,
                    InputEvent::Scroll(Vec2::new(0., delta)),
                );
                frame(&mut app, &mut core);
            }));
        }
        assert!(core.scroll_geometry(scroll).unwrap().offset.y > geometry.offset.y);
    }
    start_typing(&mut app, slot);
    for _ in 0..12 {
        core.set_time(core.now() + 0.1);
        frame(&mut app, &mut core);
    }
    core.set_focus(Some(app.page_key.unwrap()));
    // Exclude one complete warm-up cycle. Each input must reach the
    // intended slot, and every cycle must restore its original contents.
    for i in 0..(cycles + 1) * CYCLE {
        let pos = i % CYCLE;
        core.set_time(core.now() + STEP);
        let sample = measure(if pos < INSERTS { "insert" } else { "backspace" }, || {
            typing_step(i, |event| dispatch(&mut app, &mut core, event));
            frame(&mut app, &mut core);
        });
        assert_eq!(app.caret.head.slot, slot);
        let actual = page::text(app.doc(), slot);
        let length = (pos + 1).min(CYCLE - 1 - pos);
        assert_eq!(app.caret.head.byte, length);
        assert_eq!(actual.len(), original.len() + length);
        if pos + 1 == CYCLE {
            assert_eq!(actual, original);
        }
        if i >= CYCLE {
            samples.push(sample);
        }
    }
    samples
}

fn medians(samples: &[Sample]) -> impl Iterator<Item = (Sample, usize)> {
    ["scroll", "insert", "backspace"]
        .into_iter()
        .filter_map(|phase| {
            let rows: Vec<_> = samples.iter().filter(|s| s.phase == phase).collect();
            if rows.is_empty() {
                return None;
            }
            let median = |mut x: Vec<u128>| {
                x.sort_unstable();
                (x[(x.len() - 1) / 2] + x[x.len() / 2]) / 2
            };
            let sample = Sample {
                phase,
                ns: median(rows.iter().map(|s| s.ns).collect()),
                requests: median(rows.iter().map(|s| s.requests as u128).collect()) as usize,
                bytes: median(rows.iter().map(|s| s.bytes as u128).collect()) as usize,
            };
            Some((sample, rows.len()))
        })
}

#[test]
fn headless_editor_round_trip() {
    let source = fixture(20);
    for target in ["cell", "prose"] {
        let samples = exercise(&source, target, 1);
        assert_eq!(samples.len(), 2 * CYCLE);
        // On macOS with Kui alpha.91, release edit medians stayed below 1,150
        // requests in cells and 425 in prose, both under 125 KB. Allow for
        // differences in fonts and visible rows, especially during scroll.
        for (
            Sample {
                phase,
                requests,
                bytes,
                ..
            },
            count,
        ) in medians(&samples)
        {
            assert_eq!(count, if phase == "scroll" { CYCLE } else { INSERTS });
            let (max_requests, max_bytes) = match (target, phase) {
                (_, "scroll") => (3200, 350_000),
                ("cell", _) => (1800, 210_000),
                ("prose", _) => (750, 210_000),
                _ => unreachable!(),
            };
            assert!(
                requests > 0 && requests <= max_requests,
                "{target} {phase}: {requests} requests, limit {max_requests}"
            );
            assert!(
                bytes > 0 && bytes <= max_bytes,
                "{target} {phase}: {bytes} bytes, limit {max_bytes}"
            );
        }
    }
}

#[test]
#[ignore = "release measurement, see CONTRIBUTING.md"]
fn headless_editor_perf() {
    let source = std::env::var_os("CARNET_PERF_NOTE").map_or_else(
        || fixture(20),
        |path| std::fs::read_to_string(path).unwrap(),
    );
    let target = std::env::var("CARNET_PERF_TYPING").unwrap_or_else(|_| "cell".into());
    let samples = exercise(&source, &target, 6);
    if let Some(path) = std::env::var_os("CARNET_PERF_CSV") {
        let mut out = std::fs::File::create_new(path).unwrap();
        writeln!(out, "phase,ns,requests,bytes").unwrap();
        for s in &samples {
            writeln!(out, "{},{},{},{}", s.phase, s.ns, s.requests, s.bytes).unwrap();
        }
    }
    for (
        Sample {
            phase,
            ns,
            requests,
            bytes,
        },
        n,
    ) in medians(&samples)
    {
        println!("{target} {phase} (n={n}) median {ns} ns, {requests} requests, {bytes} bytes");
    }
}

#[test]
fn warm_shortcut_hints_do_not_rebuild_display_strings() {
    use crate::keys;
    let expected = keys::hint("Bold", keys::BOLD);
    let sample = measure("toolbar", || {
        assert_eq!(keys::hint("Bold", keys::BOLD), expected);
    });
    assert_eq!(sample.requests, 0);
}
