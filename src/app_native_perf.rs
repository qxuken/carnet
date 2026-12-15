//! A disposable note driven on the production native run loop. PumpRunner
//! intentionally disables the macOS display-link pacer, so must not be used.

use super::*;
use kui_native::{InputEvent, KeyMods, KeyPress};
use serde_json::json;
use std::cell::RefCell;
use std::fmt::Write;
use std::io::Write as _;
use std::path::{Path, PathBuf};

#[cfg(test)]
#[path = "app_headless_perf.rs"]
mod headless;

fn dispatch(app: &mut Carnet, core: &mut Core, event: InputEvent) {
    for event in core.handle_input(event) { app.on_event_with(event, core); }
    app.after_input(core);
}

fn typing_slot(app: &Carnet, target: &str) -> Result<Slot, &'static str> {
    let blocks = app.doc().blocks();
    match target {
        "cell" => blocks.iter().filter_map(|b| {
            let Kind::Table(t) = &b.kind else { return None };
            let row = t.rows.get(t.body()).or_else(|| t.rows.first())?;
            Some((t.rows.len(), Slot { block: b.id, cell: Some((row.id, *t.cols.first()?)) }))
        }).max_by_key(|(rows, _)| *rows).map(|(_, slot)| slot).ok_or("note has no table cells"),
        "prose" => blocks.iter().filter_map(|b| {
            let Kind::Text(text) = &b.kind else { return None };
            Some((text.len(), Slot::block(b.id)))
        }).max_by_key(|(bytes, _)| *bytes).map(|(_, slot)| slot).ok_or("note has no prose paragraphs"),
        _ => Err("CARNET_PERF_TYPING must be cell or prose"),
    }
}

fn load_note(app: &mut Carnet, source: &str) {
    app.new_note();
    let (title, doc) = carnet_core::doc::from_markdown(source);
    app.note().doc = doc;
    if let Some(title) = title { app.note().title = title; }
    app.edited();
    app.caret = Caret::at(page::first(app.doc()));
    app.focus_page = true;
    app.focus_req = None;
}

fn start_typing(app: &mut Carnet, slot: Slot) {
    app.caret = Caret::at(Pos { slot, byte: 0 });
    app.editing = true;
    app.focus_page = true;
    app.reveal = true;
}

const SUFFIX: &[u8] = b" sample text for notes";
const INSERTS: usize = 2 + SUFFIX.len();
const CYCLE: usize = INSERTS * 2;

/// One native or headless edit. A complete cycle restores the original text.
fn typing_step(index: usize, mut send: impl FnMut(InputEvent)) -> bool {
    let position = index % CYCLE;
    if position < INSERTS {
        // Vary the prefix between bursts so the native dictionary sees fresh text.
        let byte = match position {
            0 => b'a' + (index / CYCLE % 26) as u8,
            1 => b'a' + (index / (CYCLE * 26) % 26) as u8,
            _ => SUFFIX[position - 2],
        };
        send(InputEvent::Commit(char::from(byte).to_string()));
    } else {
        send(InputEvent::KeyDown(KeyPress::new(KeyCode::Backspace, KeyMods::NONE)));
        send(InputEvent::KeyUp(KeyPress::new(KeyCode::Backspace, KeyMods::NONE)));
    }
    position < INSERTS
}

struct Sample {
    phase: &'static str,
    frame: u64,
    at_ms: f64,
    started_ms: f64,
    timing: kui_native::FrameSample,
}

const PHASES: [&str; 4] = ["warmup", "scrolling", "typing warmup", "typing"];

fn requested_thread_qos() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" { fn qos_class_self() -> u32; }
        // Reads the calling thread's requested class; it does not change
        // scheduling or include temporary priority inheritance.
        Some(unsafe { qos_class_self() })
    }
    #[cfg(not(target_os = "macos"))]
    { None }
}

struct NativePerf {
    app: Carnet,
    source: PathBuf,
    output: PathBuf,
    mode: String,
    seconds: f64,
    tables: usize,
    typing_slot: Slot,
    wall: f64,
    epoch: Instant,
    phase: usize,
    phase_end: Instant,
    idle_check: bool,
    idle_started_ms: Option<f64>,
    waker: Option<Waker>,
    seen: u64,
    starts: Vec<f64>,
    previous_phase: &'static str,
    samples: Vec<Sample>,
    edits: usize,
    inputs: usize,
    direction: f32,
    focused_frames: [usize; 4],
    listening_frames: [usize; 4],
    phase_frames: [usize; 4],
    scale: f32,
    refresh: Option<f32>,
    assistive: kui_native::Assistive,
    spelling_revision: u64,
    typing_start_revision: u64,
    finished: bool,
    error: Option<String>,
    outcome: Rc<RefCell<Option<Result<(), String>>>>,
}

impl NativePerf {
    fn phase_name(&self) -> &'static str {
        if self.idle_check && self.phase == 2 { "scroll idle" } else { PHASES[self.phase] }
    }

    fn input(&mut self, core: &mut Core, event: InputEvent) {
        dispatch(&mut self.app, core, event);
    }

    fn drive(&mut self, core: &mut Core) {
        let now = Instant::now();
        let total = core.stats.total;
        if total > self.seen {
            let count = (total - self.seen) as usize;
            for (index, timing) in core.stats.iter().skip(core.stats.len().saturating_sub(count)).enumerate() {
                self.samples.push(Sample { phase: self.previous_phase, frame: self.seen + index as u64 + 1,
                    at_ms: now.duration_since(self.epoch).as_secs_f64() * 1000.0,
                    started_ms: self.starts.get((self.seen + index as u64) as usize).copied().unwrap_or(f64::NAN), timing });
            }
            self.seen = total;
        }
        self.starts.push(now.duration_since(self.epoch).as_secs_f64() * 1000.0);
        if self.finished {
            core.push_window_command(kui_native::WindowCommand::Close(kui_native::WindowId::MAIN));
            return;
        }
        if now >= self.phase_end {
            self.phase += 1;
            if self.phase == PHASES.len() || (self.idle_check && self.phase == 3) {
                self.finished = true;
                core.push_window_command(kui_native::WindowCommand::Close(kui_native::WindowId::MAIN));
                return;
            }
            if self.phase == 3 { self.typing_start_revision = core.edit.spelling.revision(); }
            core.perf_mark(&format!("native perf: {}", self.phase_name()));
            self.phase_end = now + Duration::from_secs_f64(if self.phase == 2 {
                if self.idle_check { 5.0 } else { 1.0 }
            } else { self.seconds });
            if self.idle_check && self.phase == 2 {
                self.idle_started_ms = Some(now.duration_since(self.epoch).as_secs_f64() * 1000.0);
                // One audit wake ends the quiet interval. It must not
                // supply the redraws whose absence this check measures.
                if let Some(waker) = self.waker.clone() {
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_secs(5));
                        waker.wake();
                    });
                }
            }
            if self.phase == 1 {
                if let Some(pane) = self.app.page_rect {
                    self.input(core, InputEvent::CursorMoved(Vec2::new(pane.x + 28.0, pane.y + pane.h / 2.0)));
                }
            } else if self.phase == 2 && !self.idle_check {
                start_typing(&mut self.app, self.typing_slot);
            } else if let Some(key) = self.app.page_key { core.set_focus(Some(key)); }
        }
        self.phase_frames[self.phase] += 1;
        self.focused_frames[self.phase] += usize::from(core.env.focused);
        self.refresh = core.env.refresh_hz;
        self.assistive = core.env.system.assistive;
        self.spelling_revision = core.edit.spelling.revision();
        self.listening_frames[self.phase] += usize::from(self.assistive.is_listening());
        if self.phase_frames.iter().sum::<usize>() == 1 { core.focus_window(kui_native::WindowId::MAIN); }
        match self.phase {
            1 => {
                if let Some(g) = self.app.scroll_key.and_then(|key| core.scroll_geometry(key)) {
                    if g.offset.y >= g.max_offset.y - 1.0 { self.direction = 1.0; }
                    if g.offset.y <= 1.0 { self.direction = -1.0; }
                    self.input(core, InputEvent::Scroll(Vec2::new(0.0, self.direction * g.max_offset.y / 600.0)));
                }
            }
            3 => {
                let before = page::text(self.app.doc(), self.typing_slot).len();
                let inserting = typing_step(self.inputs, |event| self.input(core, event));
                self.inputs += 1;
                let after = page::text(self.app.doc(), self.typing_slot).len();
                let changed = if inserting { before.checked_add(1) } else { before.checked_sub(1) };
                if self.app.caret.head.slot == self.typing_slot && Some(after) == changed { self.edits += 1; }
                else { self.error = Some(format!("typing failed at operation {}", self.inputs)); }
            }
            _ => {}
        }
        self.previous_phase = self.phase_name();
    }

    fn save(&self) -> Result<(), Box<dyn std::error::Error>> {
        if !self.finished { return Err("benchmark window closed before completion".into()); }
        if let Some(error) = &self.error { return Err(error.clone().into()); }
        let idle_frames = self.idle_started_ms.map(|start| self.samples.iter()
            .filter(|s| s.phase == "scroll idle" && s.started_ms >= start + 1000.0 && s.started_ms < start + 4500.0).count());
        // A visible caret may blink twice per second. A continuous render
        // loop produces hundreds of frames in this 3.5-second interval.
        let metadata = json!({
            "source": self.source, "table_mode": self.mode, "tables": self.tables,
            "runner": "Launcher::run (production native event loop and display-link pacer)",
            "window_logical": [1100, 740], "scale": self.scale,
            "display_reported_hz": self.refresh, "start_unix_seconds": self.wall,
            "spellcheck": self.app.settings.spellcheck, "spelling_revision": self.spelling_revision,
            "typing_spelling_batches": self.spelling_revision.saturating_sub(self.typing_start_revision),
            "assistive": self.assistive.name(), "laid_out_cells": self.app.cell_rects.len(),
            "duration_per_phase_seconds": self.seconds,
            "idle_check": self.idle_check,
            "idle_steady_frames": idle_frames,
            "idle_steady_seconds": if self.idle_check { Some(3.5) } else { None },
            "input": "core dispatch before the app view, one scroll or validated commit/backspace per admitted frame",
            "timing_scope": "CPU input, build, layout, encode, submit and acquire. Adjacent frame starts also include accessibility publication and event-loop scheduling. Physical presentation requires a separate trace.",
            "timestamp_scope": "elapsed_ms samples the previous frame at next entry; frame_started_ms is the labelled frame input-sampling time; physical display events establish presentation",
            "typing_target": if self.typing_slot.cell.is_some() { "cell" } else { "prose" },
            "validated_edits": self.edits, "typing_operations": self.inputs,
            "validated_cell_edits": if self.typing_slot.cell.is_some() { self.edits } else { 0 },
            "listening_frames_by_phase": self.listening_frames,
            "focused_frames_by_phase": self.focused_frames, "frames_by_phase": self.phase_frames,
            "launcher_frame_latency": crate::NATIVE_FRAME_LATENCY,
            "frame_latency_override": std::env::var("KUI_FRAME_LATENCY").ok(),
            "frame_pacing_override": std::env::var("KUI_FRAME_PACING").ok(),
            "native_window_id": kui_native::WindowId::MAIN.0,
            "requested_main_thread_qos": requested_thread_qos(),
            "requested_window_backdrop": if self.app.settings.translucent { "translucent" } else { "solid" },
        });
        let mut csv = String::from("phase,frame,elapsed_ms,frame_started_ms,input_ms,view_ms,layout_ms,render_submit_ms,maintenance_ms,acquire_wait_ms,cpu_work_ms,cpu_total_ms\n");
        for s in &self.samples {
            let t = s.timing;
            writeln!(&mut csv, "{},{},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6}", s.phase, s.frame, s.at_ms, s.started_ms, t.input_ms, t.view_ms, t.layout_ms, t.render_ms, t.maintenance_ms, t.wait_ms, t.work(), t.total())?;
        }
        std::fs::File::create_new(self.output.join("frames.csv"))?.write_all(csv.as_bytes())?;
        std::fs::File::create_new(self.output.join("metadata.json"))?
            .write_all(&serde_json::to_vec_pretty(&metadata)?)?;
        if idle_frames.is_some_and(|count| count > 12) {
            return Err(format!("scrolling stopped but {} frames rendered during 3.5 seconds of idle", idle_frames.unwrap()).into());
        }
        eprintln!("native perf: completed; {} validated edits", self.edits);
        Ok(())
    }
}

impl App for NativePerf {
    fn after_input(&mut self, core: &mut Core) { self.app.after_input(core); }
    fn setup(&mut self, waker: Waker) { self.waker = Some(waker.clone()); self.app.setup(waker); }
    fn on_wake(&mut self) { self.app.on_wake(); }
    fn before_frame(&mut self, core: &mut Core) { if core.env.window.id == kui_native::WindowId::MAIN { self.drive(core); } }
    fn view(&mut self, ui: &mut Ui<'_>) {
        self.scale = ui.scale();
        self.app.view(ui);
        if !self.finished && !(self.idle_check && self.phase == 2) { ui.request_frame(); }
    }
    fn on_event_with(&mut self, event: UiEvent, core: &mut Core) { self.app.on_event_with(event, core); }
    fn on_event(&mut self, event: UiEvent) { self.app.on_event(event); }
    fn teardown(&mut self) {
        self.app.teardown();
        *self.outcome.borrow_mut() = Some(self.save().map_err(|error| error.to_string()));
    }
}

pub fn run(note: &Path, output: &Path, mode: &str, seconds: f64) -> Result<(), Box<dyn std::error::Error>> {
    if !seconds.is_finite() || !(1.0..=120.0).contains(&seconds) { return Err("seconds must be between 1 and 120".into()); }
    let table_width = crate::settings::TableWidth::from_key(mode).ok_or("table mode must be page, window or scroll")?;
    let source = std::fs::read_to_string(note)?;
    std::fs::create_dir_all(output)?;
    for name in ["frames.csv", "metadata.json"] {
        let path = output.join(name);
        if path.symlink_metadata().is_ok() {
            return Err(format!("capture output already exists: {}", path.display()).into());
        }
    }
    let library = output.join(format!("library-{}", std::process::id()));
    std::fs::create_dir(&library)?;
    let replica = library.with_extension("replica");
    let store = Store::open_with(library, Some(replica))?;
    let translucent = match std::env::var("CARNET_PERF_WINDOW").as_deref() {
        Ok("solid") => false,
        Ok("translucent") | Err(_) => true,
        _ => return Err("CARNET_PERF_WINDOW must be solid or translucent".into()),
    };
    let backdrop = if translucent { kui_native::Backdrop::Blur } else { kui_native::Backdrop::Opaque };
    let spellcheck = std::env::var("CARNET_PERF_SPELLCHECK").as_deref() == Ok("1");
    let settings = Settings { table_width, translucent, spellcheck, check_updates: false, ..Settings::default() };
    let mut app = Carnet::with_settings(store, settings);
    app.updates = crate::update::Updates::with(None);
    let idle_check = std::env::var("CARNET_PERF_IDLE_CHECK").as_deref() == Ok("1");
    app.hud = idle_check;
    load_note(&mut app, &source);
    let tables = app.doc().blocks().iter().filter(|b| matches!(b.kind, Kind::Table(_))).count();
    let target = std::env::var("CARNET_PERF_TYPING").unwrap_or_else(|_| "cell".into());
    let typing_slot = typing_slot(&app, &target)?;
    let outcome = Rc::new(RefCell::new(None));
    let epoch = Instant::now();
    let driver = NativePerf { app, source: note.into(), output: output.into(), mode: mode.into(), seconds, tables, typing_slot,
        wall: SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_secs_f64(), epoch, phase: 0,
        phase_end: epoch + Duration::from_secs(3), idle_check, idle_started_ms: None, waker: None, seen: 0, starts: Vec::new(), previous_phase: PHASES[0], samples: Vec::new(),
        edits: 0, inputs: 0, direction: -1.0, focused_frames: [0; 4], listening_frames: [0; 4], phase_frames: [0; 4], scale: 1.0, refresh: None,
        assistive: kui_native::Assistive::Unknown, spelling_revision: 0, typing_start_revision: 0, finished: false, error: None, outcome: outcome.clone() };
    kui_native::app("Carnet — native frame measurement")
        .frame_latency(crate::NATIVE_FRAME_LATENCY)
        .chrome(kui_native::Chrome::Custom).titlebar(kui_native::Titlebar::Tall)
        .size(1100.0, 740.0).min_size(360.0, 420.0)
        .backdrop(backdrop).diagnostics(false).run(driver)?;
    outcome.take().ok_or("benchmark did not shut down cleanly")?.map_err(Into::into)
}
