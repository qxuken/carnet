//! Validate the same five release artifacts locally and in the sparse
//! assembly job. No extraction or platform-specific packers are required.
use crate::publish;
use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Seek},
    path::Path,
};

pub fn checksums(dist: &Path, version: &str) -> Result<()> {
    ensure!(
        !version.is_empty()
            && version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b)),
        "invalid release version"
    );
    let names = [
        "macos.dmg",
        "linux-arm64.tar.gz",
        "linux-x64.tar.gz",
        "windows-x64-setup.exe",
        "windows-x64.zip",
    ]
    .map(|suffix| format!("Carnet-{version}-{suffix}"));
    for entry in fs::read_dir(dist)? {
        let name = entry?.file_name();
        if name.to_string_lossy().starts_with("Carnet-") {
            ensure!(
                names.iter().any(|n| name == n.as_str()),
                "unexpected release artifact {name:?}"
            );
        }
    }
    let mut manifest = String::new();
    for name in names {
        let path = dist.join(&name);
        let meta = path
            .symlink_metadata()
            .with_context(|| format!("missing {name}"))?;
        ensure!(meta.is_file() && meta.len() > 0, "missing or empty {name}");
        let mut file = File::open(&path)?;
        check_archive(&mut file, &name).with_context(|| format!("checking {name}"))?;
        file.rewind()?;
        let mut hash = Sha256::new();
        io::copy(&mut file, &mut hash)?;
        manifest.push_str(&format!("{:x}  {name}\n", hash.finalize()));
    }
    let stage = publish::stage(dist)?;
    let temp = stage.path().join("SHA256SUMS");
    fs::write(&temp, manifest)?;
    publish::file(&temp, &dist.join("SHA256SUMS"))
}

fn check_archive(file: &mut File, name: &str) -> Result<()> {
    if name.ends_with(".zip") {
        let mut zip = zip::ZipArchive::new(file)?;
        ensure!(zip.len() == 1, "expected only carnet.exe");
        let mut entry = zip.by_name("carnet.exe")?;
        let n = io::copy(&mut entry, &mut io::sink())?;
        ensure!(
            n > 0 && n == entry.size(),
            "empty or truncated Windows executable"
        );
    } else if let Some(base) = name.strip_suffix(".tar.gz") {
        let mut tar = tar::Archive::new(GzDecoder::new(file));
        let mut expected = BTreeSet::from([
            "carnet",
            "install.sh",
            "carnet.desktop",
            "carnet.png",
            "carnet.svg",
        ]);
        for entry in tar.entries()? {
            let mut entry = entry?;
            let path = entry.path()?;
            let relative = path
                .strip_prefix(base)?
                .to_str()
                .context("invalid archive path")?;
            if relative.is_empty() && entry.header().entry_type().is_dir() {
                continue;
            }
            ensure!(
                entry.header().entry_type().is_file() && expected.remove(relative),
                "unexpected archive entry {relative}"
            );
            if matches!(relative, "carnet" | "install.sh") {
                ensure!(
                    entry.header().mode()? & 0o111 != 0,
                    "{relative} is not executable"
                );
            }
            let n = io::copy(&mut entry, &mut io::sink())?;
            ensure!(
                n > 0 && n == entry.size(),
                "empty or truncated archive entry"
            );
        }
        ensure!(expected.is_empty(), "missing archive entries {expected:?}");
        // Tar can finish before the gzip checksum and length are read.
        io::copy(&mut tar.into_inner(), &mut io::sink())?;
    }
    Ok(())
}

#[test]
fn invalid_package_set_preserves_last_manifest() -> Result<()> {
    use super::archive;
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let exe = dir.join("carnet");
    fs::write(&exe, "executable")?;
    for suffix in ["windows-x64-setup.exe", "macos.dmg"] {
        fs::write(dir.join(format!("Carnet-1-{suffix}")), "package")?;
    }
    let zip = dir.join("Carnet-1-windows-x64.zip");
    archive::windows(&exe, File::create(&zip)?)?;
    for arch in ["arm64", "x64"] {
        let base = format!("Carnet-1-linux-{arch}");
        archive::linux(
            &crate::root(),
            &exe,
            &base,
            File::create(dir.join(format!("{base}.tar.gz")))?,
        )?;
    }
    checksums(dir, "1")?;
    let sums = dir.join("SHA256SUMS");
    let original = fs::read(&sums)?;
    assert_eq!(String::from_utf8_lossy(&original).lines().count(), 5);
    assert!(checksums(dir, "2").is_err());
    let tar = dir.join("Carnet-1-linux-x64.tar.gz");
    let bytes = fs::read(&tar)?;
    fs::write(&tar, &bytes[..bytes.len() - 4])?;
    assert!(checksums(dir, "1").is_err());
    fs::write(&tar, bytes)?;
    fs::write(zip, "broken")?;
    assert!(checksums(dir, "1").is_err());
    assert_eq!(fs::read(sums)?, original);
    Ok(())
}
