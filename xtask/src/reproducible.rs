//! Remap host-specific source paths, including the registry in Cargo home.
//! Use target config so Cargo merges flags with the repository's Windows CRT
//! configuration. Explicit RUSTFLAGS from the caller still take precedence.
use crate::{process::CommandExt, root};
use anyhow::Result;
use std::{env, path::PathBuf, process::Command};

pub fn reproducible(build: &mut Command, target: &str) -> Result<()> {
    let sysroot = Command::new("rustc").args(["--print", "sysroot"]).read()?;
    let cargo = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|h| h.join(".cargo")));
    let mut paths = vec![(root(), "/carnet"), (PathBuf::from(sysroot), "/rust")];
    if let Some(home) = cargo {
        paths.push((std::path::absolute(home)?, "/cargo"));
    }
    let flags: Vec<_> = paths
        .into_iter()
        .map(|(local, stable)| format!("--remap-path-prefix={}={stable}", local.display()))
        .collect();
    // JSON strings and arrays are valid TOML for these paths, including
    // Windows backslashes and spaces. No shell or whitespace splitting.
    build.arg("--config").arg(format!(
        "target.{target}.rustflags={}",
        serde_json::to_string(&flags)?
    ));
    Ok(())
}
