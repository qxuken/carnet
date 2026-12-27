//! Shared provisioning for the Debian build image and Actions job.
use super::in_build_env;
use crate::process::CommandExt;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{env, fs, path::Path, process::Command};

const XWIN: &str = "0.23.1"; // also the release.yml cache key

// SHA-256 of the Linux musl archives published with this cargo-xwin release.
fn xwin_digest(arch: &str) -> Result<&'static str> {
    match arch {
        "aarch64" => Ok("dc0a0fb28fdd90405f69e7365bce91d2504ea7491eb4d79d5655ffa106358925"),
        "x86_64" => Ok("c492c6dfb7e5ac0eee586b796e0fc950ba13077e7f0bbb046f445d71790d5360"),
        _ => anyhow::bail!("unsupported packaging host architecture: {arch}"),
    }
}

pub(super) fn install() -> Result<()> {
    ensure!(
        cfg!(target_os = "linux")
            && in_build_env()
            && fs::read_to_string("/etc/debian_version")?.starts_with("12."),
        "Run setup inside the Debian 12 build container with CARNET_BUILD_ENV=1"
    );
    let arch = env::consts::ARCH;
    let expected = xwin_digest(arch)?;
    for arch in ["amd64", "arm64"] {
        Command::new("dpkg")
            .args(["--add-architecture", arch])
            .run()?;
    }
    Command::new("apt-get").arg("update").run()?;
    Command::new("apt-get")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .args([
            "install",
            "-y",
            "--no-install-recommends",
            "ca-certificates",
            "curl",
            "pkg-config",
            "python3-pip",
            "zip",
            "zstd",
            "nsis",
            "clang",
            "lld",
            "llvm",
            "libasound2-dev:amd64",
            "libasound2-dev:arm64",
            "libhunspell-dev:amd64",
            "libhunspell-dev:arm64",
            "libfontconfig-dev:amd64",
            "libfontconfig-dev:arm64",
            "libfreetype-dev:amd64",
            "libfreetype-dev:arm64",
        ])
        .run()?;
    // LLVM selects Windows-compatible modes from argv[0]. Debian does
    // not ship all aliases on arm64, so link the actual drivers.
    let bindir = Command::new("llvm-config").arg("--bindir").read()?;
    ensure!(!bindir.is_empty(), "missing LLVM tool directory");
    for (tool, driver) in [
        ("clang-cl", "clang"),
        ("lld-link", "lld"),
        ("llvm-lib", "llvm-ar"),
        ("llvm-rc", "llvm-rc"),
    ] {
        let src = Path::new(&bindir).join(driver);
        ensure!(src.is_file(), "missing LLVM tool {}", src.display());
        Command::new("ln")
            .arg("-sf")
            .arg(src)
            .arg(Path::new("/usr/local/bin").join(tool))
            .run()?;
    }
    Command::new("rustup")
        .args([
            "target",
            "add",
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "x86_64-pc-windows-msvc",
        ])
        .run()?;
    Command::new("pip3")
        .args([
            "install",
            "--no-cache-dir",
            "--break-system-packages",
            "cargo-zigbuild==0.23.3",
            "ziglang==0.16.0",
        ])
        .run()?;
    let url = format!(
        "https://github.com/rust-cross/cargo-xwin/releases/download/v{XWIN}/cargo-xwin-v{XWIN}.{arch}-unknown-linux-musl.tar.gz"
    );
    let archive = tempfile::NamedTempFile::new()?;
    Command::new("curl")
        .args(["-fL", "--retry", "3", "-o"])
        .arg(archive.path())
        .arg(url)
        .run()
        .context("downloading cargo-xwin")?;
    let digest = Sha256::digest(fs::read(archive.path())?);
    ensure!(
        format!("{digest:x}") == expected,
        "unexpected checksum for cargo-xwin {XWIN} ({arch})"
    );
    Command::new("tar")
        .arg("-xzf")
        .arg(archive.path())
        .args(["-C", "/usr/local/bin", "cargo-xwin"])
        .run()?;
    for tool in ["cargo-xwin", "cargo-zigbuild"] {
        Command::new(tool).arg("--version").run()?;
    }
    Command::new("makensis").arg("-VERSION").run()
}
