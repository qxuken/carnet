//! Reusable tasks for the Carnet checkout. The CLI only dispatches.
use std::path::PathBuf;

pub mod backup;
pub mod ci;
pub mod icons;
pub mod package;
pub mod perf;
pub mod process;
pub mod publish;
mod reproducible;
pub use reproducible::reproducible;
pub mod test;
pub mod web;

pub fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned()
}

/// Resolve paths using Cargo's config, including CARGO_TARGET_DIR.
pub struct Workspace {
    pub version: String,
    pub target: PathBuf,
}

pub fn workspace() -> anyhow::Result<Workspace> {
    use process::CommandExt;
    use std::process::Command;
    #[derive(serde::Deserialize)]
    struct Metadata {
        target_directory: PathBuf,
        packages: Vec<Package>,
    }
    #[derive(serde::Deserialize)]
    struct Package {
        name: String,
        version: String,
    }
    let raw = Command::new("cargo")
        .current_dir(root())
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .read()?;
    let meta: Metadata = serde_json::from_str(&raw)?;
    let app = meta
        .packages
        .into_iter()
        .find(|p| p.name == "carnet")
        .ok_or_else(|| anyhow::anyhow!("missing carnet package in workspace"))?;
    Ok(Workspace {
        version: app.version,
        target: meta.target_directory,
    })
}

/// Ask Cargo for the actual output, including overrides for target, profile and
/// target directory. Use None for the executable or Some("wasm") for a library.
pub fn build_artifact(
    build: &mut std::process::Command,
    target: &str,
    extension: Option<&str>,
) -> anyhow::Result<PathBuf> {
    use process::CommandExt;
    let messages = build
        .arg("--message-format=json-render-diagnostics")
        .read()?;
    artifact(&messages, target, extension)
}

fn artifact(messages: &str, target: &str, extension: Option<&str>) -> anyhow::Result<PathBuf> {
    use anyhow::{Context, ensure};
    let mut output = None;
    for line in messages.lines() {
        let message: serde_json::Value = serde_json::from_str(line)?;
        if message["reason"] != "compiler-artifact" || message["target"]["name"] != target {
            continue;
        }
        let mut select = |path: &str| -> anyhow::Result<()> {
            ensure!(output.is_none(), "multiple build outputs for {target}");
            output = Some(PathBuf::from(path));
            Ok(())
        };
        if let Some(ext) = extension {
            for path in message["filenames"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|f| f.as_str())
            {
                if std::path::Path::new(path)
                    .extension()
                    .is_some_and(|e| e == ext)
                {
                    select(path)?;
                }
            }
        } else if let Some(exe) = message["executable"].as_str() {
            select(exe)?;
        }
    }
    output.with_context(|| format!("Cargo did not report a build output for {target}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_only_the_requested_artifact() {
        let messages = r#"{"reason":"compiler-artifact","target":{"name":"another"},"executable":"other"}
{"reason":"compiler-artifact","target":{"name":"viewer"},"filenames":["dir/viewer.wasm","dir/viewer.rlib"],"executable":null}
{"reason":"compiler-artifact","target":{"name":"app"},"executable":"custom target/app.exe","fresh":true}
{"reason":"build-finished","success":true}"#;
        assert_eq!(
            artifact(messages, "viewer", Some("wasm")).unwrap(),
            PathBuf::from("dir/viewer.wasm")
        );
        assert_eq!(
            artifact(messages, "app", None).unwrap(),
            PathBuf::from("custom target/app.exe")
        );
        assert!(artifact(messages, "viewer", None).is_err());
        assert!(artifact(messages, "app", Some("wasm")).is_err());
        assert!(artifact(&format!("{messages}\n{messages}"), "app", None).is_err());
    }
}
