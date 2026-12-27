//! Build steps are independent so the server image can split Rust and Node
//! across stages while npm and developers can request the full build.
use crate::{
    build_artifact,
    process::{CommandExt, handoff},
    publish, root,
};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use flate2::{Compression, write::GzEncoder};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use walkdir::WalkDir;

const VITE: &str = "node_modules/vite/bin/vite.js";
const BINDGEN: &str = "0.2.129";
const TARGET: &str = "wasm32-unknown-unknown";
const LICENSES: [&str; 2] = ["Inter-OFL.txt", "SourceSerif4-OFL.md"];
const BINDINGS: [&str; 3] = ["carnet_web.js", "carnet_web.d.ts", "carnet_web_bg.wasm"];

#[derive(clap::Args)]
pub struct ToolArgs {
    /// Extra flags and paths passed unchanged to the web tool.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<OsString>,
}

#[derive(Subcommand)]
pub enum Task {
    /// Start the Vite development server.
    Dev(ToolArgs),
    /// Check Svelte and TypeScript.
    Check(ToolArgs),
    /// Run the web unit tests with Vitest.
    Test(ToolArgs),
    /// Compile the Rust viewer, run Vite and precompress the bundle.
    Build,
    /// Generate wasm bindings and stage the checked-in fonts and icons.
    Wasm,
    /// Build and compress the production page using existing bindings.
    Bundle {
        /// Web project directory, defaults to web/.
        directory: Option<PathBuf>,
    },
    /// Write gzip and optional Brotli copies of web assets.
    Compress {
        /// Defaults to web/dist.
        directory: Option<PathBuf>,
    },
    /// Regenerate WOFF2 fonts using Python fontTools and Brotli.
    Fonts {
        /// Defaults to web/fonts.
        #[arg(long)]
        output: Option<PathBuf>,
    },
}

pub fn run(task: Task) -> Result<()> {
    let web = root().join("web");
    match task {
        Task::Dev(args) => launch(dev(&web, &args.args)),
        Task::Check(args) => launch(check(&web, &args.args)),
        Task::Test(args) => launch(test(&web, &args.args)),
        Task::Build => build(&web),
        Task::Wasm => wasm(&web),
        Task::Bundle { directory } => bundle(directory.as_deref().unwrap_or(&web)),
        Task::Compress { directory } => compress(&directory.unwrap_or_else(|| web.join("dist"))),
        Task::Fonts { output } => fonts(&output.unwrap_or_else(|| web.join("fonts"))),
    }
}

const FONTS: [&str; 6] = [
    "Inter-Regular",
    "Inter-Bold",
    "Inter-Italic",
    "SourceSerif4-Regular",
    "SourceSerif4-Semibold",
    "SourceSerif4-It",
];

pub fn fonts(output: &Path) -> Result<()> {
    let source = root().join("assets/fonts");
    let python = std::env::var_os("PYTHON").unwrap_or_else(|| "python3".into());
    fs::create_dir_all(output)?;
    let stage = publish::stage(output)?;
    for font in FONTS {
        Command::new(&python)
            .args(["-m", "fontTools.ttLib.woff2", "compress", "-o"])
            .arg(stage.path().join(format!("{font}.woff2")))
            .arg(source.join(format!("{font}.ttf")))
            .run()
            .context("install fonttools and brotli for the selected PYTHON")?;
    }
    for license in LICENSES {
        fs::copy(source.join(license), stage.path().join(license))?;
    }
    for file in font_files() {
        publish::file(&stage.path().join(&file), &output.join(&file))?;
    }
    Ok(())
}

fn font_files() -> impl Iterator<Item = String> {
    FONTS
        .into_iter()
        .map(|name| format!("{name}.woff2"))
        .chain(LICENSES.map(String::from))
}

fn require_bindgen() -> Result<()> {
    let hint = format!("run cargo install --locked wasm-bindgen-cli --version {BINDGEN}");
    let version = Command::new("wasm-bindgen")
        .arg("--version")
        .read()
        .with_context(|| hint.clone())?;
    ensure!(
        version.split_whitespace().nth(1) == Some(BINDGEN),
        "found {version}, {hint}"
    );
    Ok(())
}

pub fn wasm(web: &Path) -> Result<()> {
    require_bindgen()?;
    let mut build = Command::new("cargo");
    build.current_dir(root()).args([
        "build",
        "--quiet",
        "--locked",
        "-p",
        "carnet-web",
        "--profile",
        "web",
        "--target",
        TARGET,
    ]);
    crate::reproducible(&mut build, TARGET)?;
    let wasm = build_artifact(&mut build, "carnet_web", Some("wasm")).context(
        "compiling the viewer (install its target with rustup target add wasm32-unknown-unknown)",
    )?;
    let stage = publish::stage(web)?;
    let bindings = stage.path().join("wasm");
    Command::new("wasm-bindgen")
        .args(["--target", "web", "--out-dir"])
        .arg(&bindings)
        .arg(wasm)
        .run()?;
    require_bindings(&bindings)?;
    let fonts = stage.path().join("fonts");
    fs::create_dir(&fonts)?;
    for file in font_files() {
        fs::copy(web.join("fonts").join(&file), fonts.join(&file))
            .with_context(|| format!("missing or unreadable web/fonts/{file}"))?;
    }
    let icons = root().join("assets/icon");
    fs::copy(
        icons.join("carnet-256.png"),
        stage.path().join("icon-256.png"),
    )?;
    fs::copy(icons.join("carnet.svg"), stage.path().join("icon.svg"))?;
    let public = web.join("public");
    fs::create_dir_all(&public)?;
    for icon in ["icon-256.png", "icon.svg"] {
        publish::file(&stage.path().join(icon), &public.join(icon))?;
    }
    publish::directory(&fonts, &public.join("fonts"))?;
    publish::directory(&bindings, &web.join("src/wasm"))
}

fn require_bindings(dir: &Path) -> Result<()> {
    for name in BINDINGS {
        ensure!(
            dir.join(name).is_file(),
            "missing {name}, run cargo xtask web wasm"
        );
    }
    Ok(())
}

fn require_script(web: &Path, script: &Path) -> Result<()> {
    ensure!(
        web.join(script).is_file(),
        "missing {}, run npm ci --prefix web from the checkout root",
        script.display()
    );
    Ok(())
}

fn launch(command: Command) -> Result<()> {
    let web = command
        .get_current_dir()
        .context("missing web project directory")?;
    let script = command.get_args().next().context("missing web tool")?;
    require_script(web, Path::new(script))?;
    handoff(command).context("starting the web tool (CI uses Node.js 24)")
}

fn node_tool(web: &Path, tool: &[&str], args: &[OsString]) -> Command {
    let mut command = Command::new("node");
    command.current_dir(web).args(tool).args(args);
    command
}

pub fn dev(web: &Path, args: &[OsString]) -> Command {
    node_tool(web, &[VITE], args)
}

pub fn check(web: &Path, args: &[OsString]) -> Command {
    node_tool(
        web,
        &[
            "node_modules/svelte-check/bin/svelte-check",
            "--tsconfig",
            "./tsconfig.json",
        ],
        args,
    )
}

pub fn test(web: &Path, args: &[OsString]) -> Command {
    node_tool(web, &["node_modules/vitest/vitest.mjs", "run"], args)
}

pub fn build(web: &Path) -> Result<()> {
    require_script(web, Path::new(VITE))?;
    Command::new("node")
        .arg("--version")
        .read()
        .context("install Node.js 24")?;
    wasm(web)?;
    bundle(web)
}

pub fn bundle(web: &Path) -> Result<()> {
    require_script(web, Path::new(VITE))?;
    require_bindings(&web.join("src/wasm"))?;
    stage_bundle(web, |dir| {
        node_tool(
            web,
            &[VITE, "build", "--outDir"],
            &[dir.as_os_str().to_owned()],
        )
        .run()
        .context("building the viewer (CI uses Node.js 24)")
    })
}

// Vite empties its output directory before the build finishes. Keep the last
// usable PWA intact through Vite, service worker generation and compression.
fn stage_bundle(web: &Path, render: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let stage = publish::stage(web)?;
    let dist = stage.path().join("dist");
    render(&dist)?;
    for name in [
        "index.html",
        "sw.js",
        "manifest.webmanifest",
        "icon.svg",
        "icon-256.png",
    ] {
        ensure!(
            dist.join(name).is_file(),
            "incomplete web bundle, missing {name}"
        );
    }
    for file in font_files() {
        ensure!(
            dist.join("fonts").join(&file).is_file(),
            "missing {file}, run cargo xtask web wasm"
        );
    }
    compress(&dist)?;
    publish::directory(&dist, &web.join("dist"))
}

pub fn compress(directory: &Path) -> Result<()> {
    let brotli = Command::new("brotli")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    compress_assets(directory, brotli)
}

fn compress_assets(directory: &Path, brotli: bool) -> Result<()> {
    for entry in WalkDir::new(directory) {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type().is_file()
            || !matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("wasm" | "js" | "css" | "html" | "svg")
            )
        {
            continue;
        }
        // ServeDir prefers compressed siblings. Never expose a partial file
        // or leave an earlier Brotli version after a gzip-only rebuild.
        let temp = publish::stage(path.parent().context("missing asset directory")?)?;
        let gzip = temp.path().join("gzip");
        let br = temp.path().join("brotli");
        let mut source = File::open(path)?;
        let mut gz = GzEncoder::new(File::create(&gzip)?, Compression::best());
        io::copy(&mut source, &mut gz)?;
        gz.finish()?;
        if brotli {
            Command::new("brotli")
                .args(["-q", "11", "-c", "--"])
                .arg(path)
                .stdout(File::create(&br)?)
                .run()?;
            publish::file(&br, &path.with_added_extension("br"))?;
        } else if let Err(err) = fs::remove_file(path.with_added_extension("br"))
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(err.into());
        }
        publish::file(&gzip, &path.with_added_extension("gz"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn bindgen_matches_the_viewer_pin() -> Result<()> {
        let manifest = root().join("crates/carnet-web/Cargo.toml");
        // The release coordinator builds xtask from a sparse checkout.
        if manifest.try_exists()? {
            assert!(
                fs::read_to_string(manifest)?.contains(&format!("wasm-bindgen = \"={BINDGEN}\""))
            );
        }
        Ok(())
    }

    #[test]
    fn a_clean_checkout_explains_each_missing_step_before_compiling() -> Result<()> {
        let web = tempfile::tempdir()?;
        assert!(
            build(web.path())
                .unwrap_err()
                .to_string()
                .contains("npm ci")
        );
        let vite = web.path().join(VITE);
        fs::create_dir_all(vite.parent().unwrap())?;
        fs::write(vite, "")?;
        assert!(
            bundle(web.path())
                .unwrap_err()
                .to_string()
                .contains("cargo xtask web wasm")
        );
        Ok(())
    }

    #[test]
    fn failed_or_incomplete_builds_leave_the_previous_pwa_usable() -> Result<()> {
        let web = tempfile::tempdir()?;
        let old = web.path().join("dist");
        fs::create_dir(&old)?;
        fs::write(old.join("index.html"), "last good")?;
        for interrupted in [true, false] {
            let result = stage_bundle(web.path(), |stage| {
                fs::create_dir(stage)?;
                fs::write(stage.join("index.html"), "partial")?;
                ensure!(!interrupted, "interrupted");
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(fs::read(old.join("index.html"))?, b"last good");
            assert_eq!(fs::read_dir(web.path())?.count(), 1);
        }
        Ok(())
    }

    #[test]
    fn compresses_nested_assets_once_without_changing_originals() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let nested = dir.path().join("assets folder");
        fs::create_dir(&nested)?;
        let file = nested.join("app.min.js");
        fs::write(&file, b"initial")?;
        fs::write(nested.join("image.png"), b"png")?;
        compress(dir.path())?;
        fs::write(&file, b"latest")?;
        let br = nested.join("app.min.js.br");
        fs::write(&br, b"obsolete")?;
        compress_assets(dir.path(), false)?;
        assert!(!br.exists());
        let gz = File::open(nested.join("app.min.js.gz"))?;
        let mut unpacked = String::new();
        flate2::read::GzDecoder::new(gz).read_to_string(&mut unpacked)?;
        assert_eq!(unpacked, "latest");
        assert_eq!(fs::read_to_string(file)?, unpacked);
        assert!(!nested.join("image.png.gz").exists());
        assert!(!nested.join("app.min.js.gz.gz").exists());
        Ok(())
    }
}
