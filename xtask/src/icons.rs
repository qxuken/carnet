//! Render the same icon sources for the desktop binaries, installers and PWA.
use crate::{process::CommandExt, publish, root};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

fn raster(source: &Path, size: u32, output: &Path) -> Result<()> {
    Command::new("resvg")
        .arg("-w")
        .arg(size.to_string())
        .arg(source)
        .arg(output)
        .run()
        .context("install resvg to rasterize the SVG icons")
}

pub fn render(output: Option<PathBuf>) -> Result<()> {
    let assets = root().join("assets/icon");
    let output = output.unwrap_or_else(|| assets.clone());
    std::fs::create_dir_all(&output)?;
    let stage = publish::stage(&output)?;
    render_icons(&assets, stage.path())?;
    // Only final outputs belong in the artwork directory. A missing
    // converter or an interrupted render leaves the checked-in set intact.
    for name in [
        "carnet.png",
        "carnet-dark.png",
        "carnet-256.png",
        "carnet.ico",
        "carnet.icns",
    ] {
        if name == "carnet.icns" && !cfg!(target_os = "macos") {
            continue;
        }
        publish::file(&stage.path().join(name), &output.join(name))?;
    }
    Ok(())
}

fn render_icons(assets: &Path, output: &Path) -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let png = |size, file: &Path| {
        let name = if size <= 64 {
            "carnet-small.svg"
        } else {
            "carnet.svg"
        };
        raster(&assets.join(name), size, file)
    };
    png(1024, &output.join("carnet.png"))?;
    raster(
        &assets.join("carnet-dark.svg"),
        1024,
        &output.join("carnet-dark.png"),
    )?;
    png(256, &output.join("carnet-256.png"))?;
    if cfg!(target_os = "macos") {
        let iconset = scratch.path().join("carnet.iconset");
        std::fs::create_dir(&iconset)?;
        for size in [16, 32, 128, 256, 512] {
            png(size, &iconset.join(format!("icon_{size}x{size}.png")))?;
            png(
                size * 2,
                &iconset.join(format!("icon_{size}x{size}@2x.png")),
            )?;
        }
        Command::new("iconutil")
            .args(["-c", "icns"])
            .arg(iconset)
            .arg("-o")
            .arg(output.join("carnet.icns"))
            .run()?;
    }
    let mut magick = Command::new("magick");
    for size in [16, 24, 32, 48, 64, 128, 256] {
        let path = scratch.path().join(format!("ico-{size}.png"));
        png(size, &path)?;
        magick.arg(path);
    }
    magick
        .arg(output.join("carnet.ico"))
        .run()
        .context("assembling Windows icon with ImageMagick")
}
