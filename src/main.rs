#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
// The page's editing lives in carnet-core, shared with the web editor.
use carnet_core::{history, page};
mod clip;
mod connect;
mod design;
mod disk;
mod download;
mod icons;
mod images;
#[cfg(target_os = "macos")]
mod imageio;
mod keys;
mod look;
mod oscursor;
mod settings;
mod table_layout;
mod shots;
mod signup;
mod slash;
mod store;
mod files;
mod sync;
mod update;
mod watch;
#[cfg(test)]
mod sync_tests;

// One queued frame removes a refresh of latency on the measured Metal path.
const NATIVE_FRAME_LATENCY: u32 = if cfg!(target_os = "macos") { 1 } else { 2 };

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Before settings or the notes folder are opened, through app drop:
    // no cloud download may hold startup, an event, or saving on close.
    let _local_io = disk::protect_ui_thread()?;
    // `carnet --tokens docs/tokens.json`: the design system's tokens, as
    // JSON, for the design reference. (A file, not stdout: a windowed app
    // on Windows has no console to print to.)
    let args: Vec<String> = std::env::args().collect();
    // A visible native window over an isolated copy of a supplied note.
    if let Some(i) = args.iter().position(|a| a == "--native-perf") {
        let note = args.get(i + 1).ok_or("--native-perf needs NOTE OUTPUT [page|window|scroll] [seconds]")?;
        let output = args.get(i + 2).ok_or("--native-perf needs an output directory")?;
        let mode = args.get(i + 3).map_or("page", String::as_str);
        let seconds = args.get(i + 4).map(|s| s.parse::<f64>()).transpose()?.unwrap_or(10.0);
        return app::native_perf::run(note.as_ref(), output.as_ref(), mode, seconds);
    }
    if let Some(i) = args.iter().position(|a| a == "--tokens") {
        let path = args.get(i + 1).map_or("tokens.json", String::as_str);
        std::fs::write(path, design::tokens_json())?;
        return Ok(());
    }
    // `carnet --icons <dir>`: every icon as an SVG, for the reference, and
    // each divider's ornament (`ornament-dots.svg`), which the web draws
    // its dividers from.
    if let Some(i) = args.iter().position(|a| a == "--icons") {
        let dir = std::path::PathBuf::from(args.get(i + 1).map_or("icons", String::as_str));
        std::fs::create_dir_all(&dir)?;
        for g in icons::Glyph::ALL {
            std::fs::write(dir.join(format!("{}.svg", g.slug())), g.svg("#2f2a27"))?;
        }
        for d in settings::Divider::ALL.into_iter().filter(|d| !matches!(d, settings::Divider::Text | settings::Divider::Picture)) {
            std::fs::write(dir.join(format!("ornament-{}.svg", d.key())), icons::ornament_svg(d, "#2f2a27"))?;
        }
        return Ok(());
    }
    // `carnet --screenshots docs`: the README's pictures of the app, taken
    // by the app with no window, over a demo library of its own.
    if let Some(i) = args.iter().position(|a| a == "--screenshots") {
        let dir = std::path::PathBuf::from(args.get(i + 1).map_or("screenshots", String::as_str));
        return Ok(shots::run(&dir)?);
    }
    let settings = settings::Settings::load();
    // Asked of the system once, as the window opens: the blurred desktop
    // behind it where there is one, and the library drawn over that.
    let backdrop = if settings.translucent { kui_native::Backdrop::Blur } else { kui_native::Backdrop::Opaque };
    let wheel = settings.wheel.feel();
    let wheel_limit = f32::from(settings.max_wheel_acceleration);
    // The chosen folder may be on a drive that is not there today: then
    // the default folder opens, and says so, rather than nothing at all.
    let chosen = store::default_dir(settings.dir.as_deref());
    let (store, missed) = match store::Store::open(chosen.clone()) {
        Ok(s) => (s, None),
        Err(e) => (store::Store::open(store::documents_dir())?, Some((chosen, e))),
    };
    // Sync, as it was left: on if this device was set up (sync.txt beside
    // the settings, its keys in the system's keychain), off otherwise.
    let sync_dir = settings.dir();
    let mut app = app::Carnet::with_settings(store, settings);
    if let Some(dir) = sync_dir {
        app.sync = sync::Sync::load(dir.join("sync.txt"), std::sync::Arc::new(sync::Keychain::new(dir)));
    }
    if let Some((dir, e)) = missed {
        app.error = Some(format!("Couldn't open {} ({e}); showing Documents/Carnet", dir.display()));
    }
    kui_native::app("Carnet")
        .frame_latency(NATIVE_FRAME_LATENCY)
        // The app draws its own titlebar: the page runs to the top edge.
        // A toolbar's height, so on a Mac the traffic lights sit level with
        // the strip's tools and the library's name, not above them.
        .chrome(kui_native::Chrome::Custom)
        .titlebar(kui_native::Titlebar::Tall)
        .size(1100.0, 740.0)
        .min_size(360.0, 420.0)
        .backdrop(backdrop)
        // The wheel as Settings has it (Carnet's own feel, further and
        // softer than kui's, unless a preset is chosen), from the first
        // frame; every window's, note windows' too. `KUI_WHEEL` still
        // overrides it for comparing.
        .wheel_feel(wheel)
        .wheel_acceleration(true)
        .max_wheel_acceleration(wheel_limit)
        // The title bar's and the taskbar's on Windows, the window
        // manager's on X11; a Mac takes the bundle's `.icns` instead.
        // `assets/icon/render.sh` makes both from the SVG.
        .icon_bytes(include_bytes!("../assets/icon/carnet-256.png"))
        .run(app)
}
