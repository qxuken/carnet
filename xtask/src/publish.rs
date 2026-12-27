//! Stage inside a temporary directory on the destination filesystem.
//! The caller owns the staging directory and removes it after publication.
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

/// Use an ignored, unique path under the output filesystem. SIGKILL
/// cannot leave generated bundles looking like new files in the checkout.
pub fn stage(parent: &Path) -> Result<tempfile::TempDir> {
    Ok(tempfile::Builder::new()
        .prefix(".carnet-build-")
        .tempdir_in(parent)?)
}

pub fn file(staged: &Path, destination: &Path) -> Result<()> {
    ensure!(
        staged.symlink_metadata()?.is_file(),
        "expected a staged file at {}",
        staged.display()
    );
    fs::rename(staged, destination).with_context(|| format!("publishing {}", destination.display()))
}

pub fn directory(staged: &Path, destination: &Path) -> Result<()> {
    ensure!(
        staged.symlink_metadata()?.is_dir(),
        "expected a staged directory at {}",
        staged.display()
    );
    if let Ok(meta) = destination.symlink_metadata() {
        ensure!(
            meta.is_dir(),
            "refusing to replace a non-directory at {}",
            destination.display()
        );
        // Exchange places in one operation. The previous output now lives
        // in the caller's temporary directory, even if cleanup is interrupted.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            use rustix::fs::{CWD, RenameFlags, renameat_with};
            use rustix::io::Errno;
            match renameat_with(CWD, staged, CWD, destination, RenameFlags::EXCHANGE) {
                Ok(()) => return Ok(()),
                Err(Errno::NOSYS | Errno::INVAL | Errno::NOTSUP) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    replace_directory(staged, destination)
}

// Windows and filesystems without directory exchange. Keep the recovery
// path outside temporary staging so a crash cannot discard the last build.
fn replace_directory(staged: &Path, destination: &Path) -> Result<()> {
    let mut name = destination
        .file_name()
        .context("expected a named destination")?
        .to_owned();
    name.push(".xtask-previous");
    let previous = destination.with_file_name(name);
    if previous.try_exists()? {
        ensure!(
            !destination.try_exists()? && previous.symlink_metadata()?.is_dir(),
            "inspect {} before retrying publication",
            previous.display()
        );
        fs::rename(&previous, destination)?;
    }
    let replacing = destination.try_exists()?;
    if replacing {
        fs::rename(destination, &previous)?;
    }
    if let Err(error) = fs::rename(staged, destination) {
        if replacing {
            fs::rename(&previous, destination).with_context(|| {
                format!("recover the previous output at {}", previous.display())
            })?;
        }
        return Err(error.into());
    }
    if replacing {
        // Only the directory moved by this invocation is ours to remove.
        fs::remove_dir_all(previous)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_stage_never_removes_the_last_build() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("release.zip");
        let stage = root.path().join("missing");
        fs::write(&path, "old")?;
        assert!(file(&stage, &path).is_err());
        assert_eq!(fs::read(&path)?, b"old");
        let dir = root.path().join("web output");
        fs::create_dir(&dir)?;
        fs::write(dir.join("app"), "old")?;
        assert!(replace_directory(&stage, &dir).is_err());
        assert_eq!(fs::read(dir.join("app"))?, b"old");
        Ok(())
    }

    #[test]
    fn interrupted_directory_swap_is_recoverable() -> Result<()> {
        let root = tempfile::tempdir()?;
        let stage = root.path().join("stage");
        let dir = root.path().join("dist");
        let prior = root.path().join("dist.xtask-previous");
        fs::create_dir(&prior)?;
        fs::write(prior.join("app"), "old")?;
        assert!(replace_directory(&stage, &dir).is_err());
        assert_eq!(fs::read(dir.join("app"))?, b"old");
        fs::create_dir(&stage)?;
        fs::write(stage.join("index"), "new")?;
        directory(&stage, &dir)?;
        assert_eq!(fs::read(dir.join("index"))?, b"new");
        assert!(!dir.join("app").exists());
        Ok(())
    }
}
