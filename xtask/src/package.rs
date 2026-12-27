//! Build installers in dist/ from the release profile. The same Linux
//! packaging code runs in CI and in the local cross-build container.
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use clap::{Subcommand, ValueEnum};

use crate::{process::CommandExt, publish};

pub mod archive;
pub mod verify;

mod setup;

const IMAGE: &str = "carnet-build";

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    pub platform: Platform,
}

#[derive(Subcommand)]
pub enum Platform {
    /// Install build dependencies as root in the disposable Debian build image.
    Setup,
    /// Apple silicon app and disk image. Requires a Mac with Xcode tools.
    Mac,
    /// x64 NSIS installer and portable ZIP. Cross-build with cargo-xwin and Docker.
    Windows,
    /// Linux tarballs for glibc 2.28 or newer. Requires Docker outside CI.
    Linux {
        #[arg(long, value_enum, default_value = "both")]
        arch: Arch,
    },
    /// Check five release artifacts and write SHA256SUMS in dist/.
    Verify {
        /// Defaults to the workspace version. Required in a sparse checkout.
        #[arg(long)]
        version: Option<String>,
        /// Directory containing the downloaded or locally built packages.
        #[arg(long)]
        directory: Option<PathBuf>,
    },
    /// Build all five packages on a Mac.
    All,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Arch {
    X64,
    Arm64,
    Both,
}

impl Arch {
    fn targets(self) -> &'static [(&'static str, &'static str)] {
        const X64: (&str, &str) = ("x64", "x86_64-unknown-linux-gnu");
        const ARM64: (&str, &str) = ("arm64", "aarch64-unknown-linux-gnu");
        match self {
            Self::X64 => &[X64],
            Self::Arm64 => &[ARM64],
            Self::Both => &[X64, ARM64],
        }
    }
}

pub fn run(args: Args) -> Result<()> {
    match args.platform {
        Platform::Setup => setup::install(),
        Platform::Mac => Build::new()?.mac(),
        Platform::Windows => Build::new()?.windows(),
        Platform::Linux { arch } => Build::new()?.linux(arch),
        Platform::Verify { version, directory } => {
            let version = match version {
                Some(v) => v,
                None => crate::workspace()?.version,
            };
            verify::checksums(
                &directory.unwrap_or_else(|| crate::root().join("dist")),
                &version,
            )
        }
        Platform::All => {
            let build = Build::new()?;
            build.mac()?;
            build.windows()?;
            build.linux(Arch::Both)?;
            verify::checksums(&build.dist, &build.version)
        }
    }
}

fn in_build_env() -> bool {
    env::var("CARNET_BUILD_ENV").is_ok_and(|v| v == "1")
}

struct Build {
    root: PathBuf,
    dist: PathBuf,
    target: PathBuf,
    version: String,
}

impl Build {
    fn new() -> Result<Self> {
        let root = crate::root();
        let dist = root.join("dist");
        let crate::Workspace { version, target } = crate::workspace()?;
        fs::create_dir_all(&dist)?;
        Ok(Self {
            root,
            dist,
            target,
            version,
        })
    }

    /// Mount sources read-only. Scratch builds stay off the macOS host
    /// filesystem, where compiler memory maps can fail under Docker.
    fn container(&self) -> Result<Command> {
        Command::new("docker")
            .current_dir(&self.root)
            .args([
                "build",
                "-q",
                "-t",
                IMAGE,
                "-f",
                "packaging/Dockerfile",
                ".",
            ])
            .run()
            .context("building the installer image requires Docker")?;
        let mut cmd = Command::new("docker");
        cmd.args(["run", "--rm", "-v"])
            .arg(format!("{}:/src/carnet:ro", self.root.display()))
            .arg("-v")
            .arg(format!("{}:/src/carnet/dist", self.dist.display()))
            .args(["-w", "/src/carnet"]);
        Ok(cmd)
    }

    fn compile(&self, cargo: &mut Command, triple: &str) -> Result<PathBuf> {
        println!("Building {triple}");
        crate::reproducible(cargo, triple)?;
        crate::build_artifact(cargo.current_dir(&self.root), "carnet", None)
    }

    fn linux(&self, arch: Arch) -> Result<()> {
        if !in_build_env() {
            // Keep the standalone executables alongside the tarballs, as
            // before. Only final copies go through the host bind mount.
            let binaries = self.target.join("linux");
            fs::create_dir_all(&binaries)?;
            return self
                .container()?
                .args(["-v", "carnet-linux-target:/target", "-v"])
                .arg(format!("{}:/target/linux", binaries.display()))
                .args([
                    "-v",
                    "carnet-cargo-registry:/usr/local/cargo/registry",
                    "-e",
                    "CARGO_TARGET_DIR=/target",
                    IMAGE,
                    "carnet-xtask",
                    "package",
                    "linux",
                    "--arch",
                    arch.to_possible_value().unwrap().get_name(),
                ])
                .run();
        }
        for &(name, triple) in arch.targets() {
            let binary = self.compile(&mut zigbuild(triple), triple)?;
            let out = self.tarball(name, &binary)?;
            publish_binary(&binary, &self.target.join("linux").join(triple))?;
            println!("{}", out.display());
        }
        Ok(())
    }

    fn tarball(&self, name: &str, binary: &Path) -> Result<PathBuf> {
        let base = format!("Carnet-{}-linux-{name}", self.version);
        let out = self.dist.join(format!("{base}.tar.gz"));
        let work = tempfile::tempdir_in(&self.dist)?;
        let staged = work.path().join("package.tar.gz");
        archive::linux(&self.root, binary, &base, fs::File::create(&staged)?)?;
        publish::file(&staged, &out)?;
        Ok(out)
    }

    fn windows(&self) -> Result<()> {
        let triple = "x86_64-pc-windows-msvc";
        let mut cargo = if cfg!(windows) {
            cargo_release(&["build"], triple)
        } else {
            // build.rs uses llvm-rc for the icon. Homebrew's LLVM is keg-only.
            let llvm = ["/opt/homebrew/opt/llvm/bin", "/usr/local/opt/llvm/bin"]
                .map(PathBuf::from)
                .into_iter()
                .filter(|p| p.is_dir());
            let path = env::var_os("PATH").unwrap_or_default();
            let path = env::join_paths(llvm.chain(env::split_paths(&path)))?;
            if !env::split_paths(&path).any(|p| p.join("llvm-rc").is_file()) {
                eprintln!("warning: missing llvm-rc, carnet.exe will lack its application icon");
            }
            let mut command = cargo_release(&["xwin", "build"], triple);
            command.env("PATH", path);
            command
        };
        let exe = self.compile(&mut cargo, triple)?;
        self.windows_packages(&exe, |staged_exe, staged_setup| {
            let nsis = |cmd: &mut Command, exe: &Path, out: &Path| {
                cmd.arg("-V2")
                    .arg(format!("-DVERSION={}", self.version))
                    .arg(format!("-DEXE={}", exe.display()))
                    .arg(format!("-DOUT={}", out.display()))
                    .arg("packaging/windows/carnet.nsi")
                    .run()
            };
            if cfg!(windows) || in_build_env() {
                nsis(
                    Command::new("makensis").current_dir(&self.root),
                    staged_exe,
                    staged_setup,
                )
            } else {
                // The container mounts dist/ read-write. Both staged paths
                // must use that mount, even with a custom Cargo target.
                let mounted = |file: &Path| -> Result<PathBuf> {
                    Ok(Path::new("/src/carnet/dist").join(file.strip_prefix(&self.dist)?))
                };
                nsis(
                    self.container()?.args([IMAGE, "makensis"]),
                    &mounted(staged_exe)?,
                    &mounted(staged_setup)?,
                )
            }
        })
    }

    fn windows_packages(
        &self,
        exe: &Path,
        installer: impl FnOnce(&Path, &Path) -> Result<()>,
    ) -> Result<()> {
        let base = format!("Carnet-{}-windows-x64", self.version);
        let setup = self.dist.join(format!("{base}-setup.exe"));
        let zip = self.dist.join(format!("{base}.zip"));
        let work = tempfile::tempdir_in(&self.dist)?;
        let snapshot = work.path().join("carnet.exe");
        let staged_setup = work.path().join("setup.exe");
        let staged_zip = work.path().join("portable.zip");
        // Freeze the input for both formats. NSIS otherwise records the
        // compiler's filesystem timestamp, which varies between checkouts.
        {
            let mut copy = fs::File::create(&snapshot)?;
            std::io::copy(&mut fs::File::open(exe)?, &mut copy)?;
            // Midnight UTC on 2000-01-01 is representable as a DOS time.
            copy.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800))?;
        }
        installer(&snapshot, &staged_setup)?;
        ensure!(
            staged_setup.metadata()?.len() > 0,
            "makensis produced an empty installer"
        );
        archive::windows(&snapshot, fs::File::create(&staged_zip)?)?;
        publish::file(&staged_setup, &setup)?;
        publish::file(&staged_zip, &zip)?;
        println!("{}\n{}", setup.display(), zip.display());
        Ok(())
    }

    fn mac(&self) -> Result<()> {
        ensure!(
            cfg!(target_os = "macos"),
            "the app and disk image require macOS"
        );
        let triple = "aarch64-apple-darwin";
        let binary = self.compile(
            cargo_release(&["build"], triple).env("MACOSX_DEPLOYMENT_TARGET", "11.0"),
            triple,
        )?;
        let work = self.dist.join("mac");
        fs::create_dir_all(&work)?;
        let stage = tempfile::tempdir_in(&work)?;
        let app = stage.path().join("Carnet.app");
        let contents = app.join("Contents");
        fs::create_dir_all(contents.join("MacOS"))?;
        fs::create_dir(contents.join("Resources"))?;
        fs::copy(binary, contents.join("MacOS/carnet"))?;
        fs::copy(
            self.root.join("assets/icon/carnet.icns"),
            contents.join("Resources/carnet.icns"),
        )?;
        let template = fs::read_to_string(self.root.join("packaging/macos/Info.plist"))?;
        let plist = contents.join("Info.plist");
        fs::write(&plist, template.replace("@VERSION@", &self.version))?;
        fs::write(contents.join("PkgInfo"), "APPL????")?;
        Command::new("plutil")
            .args(["-lint", "-s"])
            .arg(plist)
            .run()?;

        let identity = env::var_os("CARNET_SIGN_IDENTITY").filter(|id| !id.is_empty());
        let mut signer = Command::new("codesign");
        signer.arg("--force");
        if let Some(id) = &identity {
            signer
                .args(["--options", "runtime", "--timestamp", "--sign"])
                .arg(id);
        } else {
            println!("Signing ad hoc (no CARNET_SIGN_IDENTITY)");
            signer.args(["--sign", "-"]);
        }
        signer
            .args(["--identifier", "dev.qxuken.carnet"])
            .arg(&app)
            .run()?;
        verify_signature(&app)?;

        Command::new("ln")
            .args(["-s", "/Applications"])
            .arg(stage.path().join("Applications"))
            .run()?;
        let dmg = self.dist.join(format!("Carnet-{}-macos.dmg", self.version));
        // Keep the image outside the source folder and off the release
        // path until signing, notarization and verification all succeed.
        let output = tempfile::tempdir_in(&self.dist)?;
        let staged_dmg = output.path().join("Carnet.dmg");
        Command::new("hdiutil")
            .args(["create", "-quiet", "-volname"])
            .arg(format!("Carnet {}", self.version))
            .arg("-srcfolder")
            .arg(stage.path())
            .args(["-fs", "HFS+", "-format", "UDZO"])
            .arg(&staged_dmg)
            .run()?;
        if let Some(id) = identity {
            Command::new("codesign")
                .args(["--force", "--timestamp", "--sign"])
                .arg(id)
                .arg(&staged_dmg)
                .run()?;
            if let Some(profile) = env::var_os("CARNET_NOTARY_PROFILE").filter(|p| !p.is_empty()) {
                notarize(&staged_dmg, &profile, &work.join("notarization.json"))?;
            }
        }
        Command::new("hdiutil")
            .args(["verify", "-quiet"])
            .arg(&staged_dmg)
            .run()?;
        let installed = work.join("Carnet.app");
        publish::directory(&app, &installed)?;
        publish::file(&staged_dmg, &dmg)?;
        println!("{}\n{}", installed.display(), dmg.display());
        Ok(())
    }
}

fn publish_binary(binary: &Path, directory: &Path) -> Result<()> {
    fs::create_dir_all(directory)?;
    let temp = tempfile::tempdir_in(directory)?;
    let staged = temp.path().join("carnet");
    fs::copy(binary, &staged)?;
    publish::file(&staged, &directory.join("carnet"))
}

fn cargo_release(subcommand: &[&str], target: &str) -> Command {
    let mut cargo = Command::new("cargo");
    // Select just the shipped binary. Keeping the workspace package set
    // preserves the release build's existing dependency feature unification.
    cargo.args(subcommand).args([
        "--release",
        "--locked",
        "--bin",
        "carnet",
        "--target",
        target,
    ]);
    cargo
}

// Debian's multiarch pkg-config path differs from Rust's triple. Let ALSA
// resolve against the system library at run time on older glibc versions.
fn zigbuild(triple: &str) -> Command {
    let pc = format!("/usr/lib/{}/pkgconfig", triple.replace("-unknown-", "-"));
    let target = triple.to_ascii_uppercase().replace('-', "_");
    // Unlike cargo xwin, zigbuild is itself the build subcommand.
    let mut cmd = cargo_release(&["zigbuild"], &format!("{triple}.2.28"));
    cmd.env("PKG_CONFIG_ALLOW_CROSS", "1")
        .env("PKG_CONFIG_PATH", &pc)
        .env("PKG_CONFIG_LIBDIR", &pc)
        .env(
            format!("CARGO_TARGET_{target}_RUSTFLAGS"),
            "-C link-arg=-Wl,--allow-shlib-undefined",
        );
    cmd
}

fn verify_signature(path: &Path) -> Result<()> {
    Command::new("codesign")
        .args(["--verify", "--strict"])
        .arg(path)
        .run()
}

fn notarize(dmg: &Path, profile: &std::ffi::OsStr, report: &Path) -> Result<()> {
    // Preserve the diagnostic report even when the submission fails.
    let result = Command::new("xcrun")
        .args(["notarytool", "submit"])
        .arg(dmg)
        .arg("--keychain-profile")
        .arg(profile)
        .args(["--wait", "--output-format", "json"])
        .stderr(Stdio::inherit())
        .output()?;
    fs::write(report, &result.stdout)?;
    ensure!(
        result.status.success(),
        "notarytool failed. See {}",
        report.display()
    );
    let response: serde_json::Value = serde_json::from_slice(&result.stdout)?;
    ensure!(
        response["status"] == "Accepted",
        "notarization failed. See {}",
        report.display()
    );
    for action in ["staple", "validate"] {
        Command::new("xcrun")
            .args(["stapler", action])
            .arg(dmg)
            .run()?;
    }
    verify_signature(dmg)?;
    Command::new("spctl")
        .args([
            "--assess",
            "--type",
            "open",
            "--context",
            "context:primary-signature",
            "--verbose=2",
        ])
        .arg(dmg)
        .run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compile_uses_the_executable_reported_by_cargo() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().to_owned();
        fs::create_dir(root.join("src"))?;
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = 'carnet'\nversion = '0.1.0'\nedition = '2024'\n[workspace]\n",
        )?;
        fs::write(root.join("src/main.rs"), "fn main() {}")?;
        let build = Build {
            target: root.join("target"),
            dist: root.join("dist"),
            version: "0.1.0".into(),
            root,
        };
        let output = build.root.join("custom build");
        let triple = Command::new("rustc")
            .args(["--print", "host-tuple"])
            .read()?;
        let mut cargo = Command::new("cargo");
        cargo
            .args(["build", "--offline", "--target-dir"])
            .arg(&output);
        let exe = build.compile(&mut cargo, &triple)?;
        assert!(exe.is_file() && exe.canonicalize()?.starts_with(output.canonicalize()?));
        Ok(())
    }

    #[test]
    fn linux_architectures_select_matching_libraries_and_linker() {
        assert_eq!(
            Arch::Both.targets(),
            &[Arch::X64.targets()[0], Arch::Arm64.targets()[0]]
        );
        for &(name, triple) in Arch::Both.targets() {
            let pkg_config = if name == "x64" {
                "/usr/lib/x86_64-linux-gnu/pkgconfig"
            } else {
                "/usr/lib/aarch64-linux-gnu/pkgconfig"
            };
            let cargo = zigbuild(triple);
            assert_eq!(
                cargo.get_args().collect::<Vec<_>>(),
                [
                    "zigbuild",
                    "--release",
                    "--locked",
                    "--bin",
                    "carnet",
                    "--target",
                    &format!("{triple}.2.28")
                ]
            );
            let vars: std::collections::HashMap<_, _> = cargo
                .get_envs()
                .map(|(key, value)| (key.to_str().unwrap(), value.unwrap().to_str().unwrap()))
                .collect();
            assert_eq!(vars["PKG_CONFIG_PATH"], pkg_config);
            assert_eq!(vars["PKG_CONFIG_LIBDIR"], pkg_config);
            assert_eq!(vars["PKG_CONFIG_ALLOW_CROSS"], "1");
            let flags = if name == "x64" {
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"
            } else {
                "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS"
            };
            assert!(vars[flags].contains("--allow-shlib-undefined"));
        }
    }

    #[test]
    fn mac_bundle_replaces_stale_files_and_preserves_last_build_on_failure() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let stage = tempfile::tempdir_in(temp.path())?;
        let app = stage.path().join("Carnet.app");
        let installed = temp.path().join("Carnet.app");
        fs::create_dir(&installed)?;
        fs::write(installed.join("obsolete"), b"old")?;
        assert!(publish::directory(&app, &installed).is_err());
        assert_eq!(fs::read(installed.join("obsolete"))?, b"old");
        fs::create_dir(&app)?;
        fs::write(app.join("current"), b"new")?;
        publish::directory(&app, &installed)?;
        drop(stage);
        assert!(!installed.join("obsolete").exists());
        assert_eq!(fs::read(installed.join("current"))?, b"new");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn linux_tarball_contains_a_runnable_installer_and_exact_binary() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let build = Build {
            root: crate::root(),
            target: temp.path().into(),
            dist: temp.path().into(),
            version: "1.2.3".into(),
        };
        let exe = temp.path().join("test binary");
        fs::write(&exe, b"executable")?;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
        let binaries = build.target.join("linux").join(Arch::Arm64.targets()[0].1);
        publish_binary(&exe, &binaries)?;
        let standalone = binaries.join("carnet");
        assert_eq!(fs::read(&standalone)?, b"executable");
        assert_ne!(standalone.metadata()?.permissions().mode() & 0o100, 0);
        let archive = build.tarball("arm64", &exe)?;
        assert_eq!(archive, temp.path().join("Carnet-1.2.3-linux-arm64.tar.gz"));
        Command::new("tar")
            .current_dir(temp.path())
            .arg("-xzf")
            .arg(archive)
            .run()?;
        let dir = temp.path().join("Carnet-1.2.3-linux-arm64");
        assert_eq!(fs::read(dir.join("carnet"))?, b"executable");
        for name in ["install.sh", "carnet"] {
            assert_ne!(dir.join(name).metadata()?.permissions().mode() & 0o100, 0);
        }
        for name in ["carnet.png", "carnet.svg", "carnet.desktop"] {
            assert!(dir.join(name).metadata()?.len() > 0);
        }
        // The shipped script uses GNU install. Run it on Linux with an
        // isolated prefix and home so the test cannot touch user's files.
        if cfg!(target_os = "linux") {
            let prefix = temp.path().join("prefix");
            let mut install = Command::new(dir.join("install.sh"));
            install
                .env("PREFIX", &prefix)
                .env("HOME", temp.path())
                .run()?;
            assert_eq!(fs::read(prefix.join("bin/carnet"))?, b"executable");
            let desktop = prefix.join("share/applications/carnet.desktop");
            let expected = format!("Exec={}/bin/carnet", prefix.display());
            assert!(
                fs::read_to_string(&desktop)?
                    .lines()
                    .any(|line| line == expected)
            );
            install.arg("--uninstall").run()?;
            assert!(!prefix.join("bin/carnet").exists());
            assert!(!desktop.exists());
        }
        Ok(())
    }

    #[test]
    fn interrupted_installer_keeps_prior_packages() -> Result<()> {
        use std::io::Read;
        let temp = tempfile::tempdir()?;
        let build = Build {
            root: crate::root(),
            target: temp.path().into(),
            dist: temp.path().into(),
            version: "1.2.3".into(),
        };
        let exe = temp.path().join("target path.exe");
        let setup = temp.path().join("Carnet-1.2.3-windows-x64-setup.exe");
        let zip = temp.path().join("Carnet-1.2.3-windows-x64.zip");
        fs::write(&exe, b"executable")?;
        fs::write(&setup, b"old setup")?;
        fs::write(&zip, b"old zip")?;
        let failure = build.windows_packages(&exe, |_, out| {
            fs::write(out, b"truncated")?;
            anyhow::bail!("interrupted")
        });
        assert!(failure.is_err());
        assert_eq!(fs::read(&setup)?, b"old setup");
        assert_eq!(fs::read(&zip)?, b"old zip");

        build.windows_packages(&exe, |snapshot, out| {
            fs::write(&exe, b"subsequent build")?;
            assert_eq!(fs::read(snapshot)?, b"executable");
            fs::write(out, b"new setup")?;
            Ok(())
        })?;
        assert_eq!(fs::read(setup)?, b"new setup");
        let mut zip = zip::ZipArchive::new(fs::File::open(zip)?)?;
        assert_eq!(zip.len(), 1);
        let mut entry = zip.by_name("carnet.exe")?;
        let mut bytes = vec![];
        entry.read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"executable");
        Ok(())
    }

    #[test]
    fn archive_bytes_ignore_checkout_metadata_and_line_endings() -> Result<()> {
        use std::time::{Duration, UNIX_EPOCH};
        let package = |dir: &Path, seconds: u64, mode: u32, newline: &str| -> Result<_> {
            fs::create_dir_all(dir.join("packaging/linux"))?;
            fs::create_dir_all(dir.join("assets/icon"))?;
            for path in [
                "packaging/linux/install.sh",
                "packaging/linux/carnet.desktop",
                "assets/icon/carnet.svg",
            ] {
                let text = fs::read_to_string(crate::root().join(path))?;
                fs::write(
                    dir.join(path),
                    text.replace("\r\n", "\n").replace('\n', newline),
                )?;
            }
            fs::write(dir.join("assets/icon/carnet-256.png"), b"binary\r\n")?;
            let build = Build {
                root: dir.into(),
                target: dir.into(),
                dist: dir.into(),
                version: "1.2.3".into(),
            };
            let exe = dir.join("carnet.exe");
            fs::write(&exe, b"same bytes")?;
            fs::File::options()
                .write(true)
                .open(&exe)?
                .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&exe, fs::Permissions::from_mode(mode))?;
            }
            #[cfg(not(unix))]
            let _ = mode;
            let tar = build.tarball("arm64", &exe)?;
            let zip = dir.join("portable.zip");
            archive::windows(&exe, fs::File::create(&zip)?)?;
            Ok((fs::read(tar)?, fs::read(zip)?))
        };
        let a = tempfile::tempdir()?;
        let b = tempfile::tempdir()?;
        let first = package(a.path(), 1_500_000_000, 0o644, "\n")?;
        let second = package(b.path(), 1_700_000_000, 0o755, "\r\n")?;
        assert!(first.0 == second.0, "tarball changed");
        assert!(first.1 == second.1, "ZIP changed");
        Ok(())
    }
}
