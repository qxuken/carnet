//! Recovery drills share the production CLI and server build selection.
//! Run the compiled executable for nested jobs, including in environments
//! stripped down to just the disposable services' settings.
use crate::{
    process::{CommandExt, handoff},
    root, workspace,
};
use anyhow::{Context, Result, ensure};
use clap::{Subcommand, ValueEnum};
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Copy, ValueEnum, PartialEq)]
pub enum Suite {
    Alerts,
    Retention,
    Continuity,
    RestoreGuard,
    Vault,
    Backup,
}

#[derive(Subcommand)]
pub enum Task {
    /// Run all backup tests, or just the selected suites.
    Backup { suites: Vec<Suite> },
    /// Run the offline Chromium scenario using the production web build.
    Browser {
        /// Include PostgreSQL, S3, migration and disaster recovery.
        #[arg(long)]
        storage: bool,
    },
}

fn needs_server(suites: &[Suite]) -> bool {
    suites.is_empty()
        || suites
            .iter()
            .any(|s| !matches!(s, Suite::Alerts | Suite::Retention))
}

fn server(storage: bool) -> Result<PathBuf> {
    if let Some(path) = env::var_os("CARNET_TEST_BINARY") {
        let binary = std::path::absolute(path)?;
        ensure!(
            binary.is_file(),
            "CARNET_TEST_BINARY does not name a server executable: {}",
            binary.display()
        );
        return Ok(binary);
    }
    let mut build = Command::new("cargo");
    build.current_dir(root()).args([
        "build",
        "--locked",
        "-p",
        "carnet-server",
        "--bin",
        "carnet-server",
    ]);
    if storage {
        build.args(["--features", "postgres,s3"]);
    }
    crate::build_artifact(&mut build, "carnet-server", None)
}

/// Prepare a drill without replacing the caller. This builds the server if
/// needed. Nested archive operations use the supplied xtask executable.
pub fn command(task: Task, runner: &Path) -> Result<Command> {
    let mut command = match task {
        Task::Backup { suites } => {
            let mut python = Command::new("python3");
            python
                .current_dir(root().join("xtask/python"))
                .args(["-B", "-E", "-s", "-m", "unittest"]);
            if needs_server(&suites) {
                python.env("CARNET_TEST_BINARY", server(true)?);
            }
            if suites.is_empty() {
                python.args(["discover", "-t", ".", "-s", "tests"]);
            }
            for s in suites {
                let module = s.to_possible_value().unwrap().get_name().replace('-', "_");
                python.arg(format!("tests.test_{module}"));
            }
            python
        }
        Task::Browser { storage } => {
            ensure!(
                root().join("web/dist/index.html").is_file(),
                "run cargo xtask web build first"
            );
            let mut node = Command::new("node");
            // Also honor the documented npm install location if Cargo's
            // target directory was overridden after installing Playwright.
            let target = workspace()?.target;
            let default = root().join("target");
            let mut modules = vec![target.join("browser-tests/node_modules")];
            if default != target {
                modules.push(default.join("browser-tests/node_modules"));
            }
            if let Some(paths) = env::var_os("NODE_PATH") {
                modules.extend(env::split_paths(&paths));
            }
            let paths = env::join_paths(modules)?;
            Command::new("node")
                .current_dir(root().join("xtask/browser"))
                .env("NODE_PATH", &paths)
                .args(["-e", "require.resolve('playwright')"])
                .read()
                .context("install Node 24, run npm install --prefix target/browser-tests playwright@1.65.1 and install Chromium (see CONTRIBUTING.md)")?;
            node.current_dir(root())
                .args(["--test", "xtask/browser/offline.test.cjs"])
                .env("NODE_PATH", paths)
                .env("CARNET_TEST_BINARY", server(storage)?)
                .env("CARNET_TEST_STORAGE", if storage { "1" } else { "0" });
            node
        }
    };
    command.env("CARNET_XTASK", std::path::absolute(runner)?);
    Ok(command)
}

/// A drill launches the server repeatedly. Another Cargo invocation can
/// replace the shared executable with a different set of features between
/// launches. Keep one private copy until the whole drill has finished.
fn pin_server(child: &mut Command) -> Result<Option<tempfile::TempDir>> {
    let Some(binary) = child.get_envs().find_map(|(k, v)| {
        if k == "CARNET_TEST_BINARY" {
            v.map(PathBuf::from)
        } else {
            None
        }
    }) else {
        return Ok(None);
    };
    // Stay on the build volume, since the system temp directory may be noexec.
    let dir = tempfile::Builder::new()
        .prefix(".carnet-drill-")
        .tempdir_in(binary.parent().context("missing server build directory")?)?;
    let copy = dir
        .path()
        .join(binary.file_name().context("missing server name")?);
    std::fs::copy(&binary, &copy).context("copying the server for the recovery drill")?;
    child.env("CARNET_TEST_BINARY", copy);
    Ok(Some(dir))
}

pub fn run(task: Task) -> Result<()> {
    // The fixtures deliberately use --pull=never. Fail once before compiling
    // or creating any services, with the same prerequisites as the CI job.
    let storage = match &task {
        Task::Backup { suites } => needs_server(suites),
        Task::Browser { storage } => *storage,
    };
    if storage || matches!(task, Task::Backup { .. }) {
        Command::new("python3")
            .args([
                "-I",
                "-B",
                "-c",
                "import fcntl, sys; sys.exit(sys.version_info < (3, 10))",
            ])
            .read()
            .context("recovery drills require Python 3.10+ on a POSIX host")?;
    }
    if storage {
        for image in ["postgres:17", "rustfs/rustfs:latest"] {
            Command::new("docker")
                .args(["image", "inspect", "--format", "{{.Id}}", image])
                .read()
                .with_context(|| {
                    format!("start the local Docker engine and run docker pull {image}")
                })?;
        }
        let needs = |suite| match &task {
            Task::Backup { suites } => suites.is_empty() || suites.contains(&suite),
            Task::Browser { .. } => true,
        };
        if needs(Suite::Backup) {
            Command::new("restic")
                .arg("version")
                .read()
                .context("install Restic for off-site recovery")?;
        }
        if needs(Suite::Vault) {
            for program in ["age", "age-keygen"] {
                Command::new(program)
                    .arg("--version")
                    .read()
                    .with_context(|| format!("install {program} for immutable recovery"))?;
            }
        }
    }
    let mut child = command(task, &env::current_exe()?)?;
    // Explicit overrides can be installed in a read-only directory.
    if env::var_os("CARNET_TEST_BINARY").is_none()
        && let Some(_server) = pin_server(&mut child)?
    {
        return child.run();
    }
    handoff(child)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_parallel_build_cannot_change_the_server_mid_drill() -> Result<()> {
        let target = tempfile::tempdir()?;
        let binary = target.path().join("custom server.exe");
        std::fs::write(&binary, b"postgres,s3")?;
        let mut child = Command::new("python3");
        assert!(pin_server(&mut child)?.is_none());
        child.env("CARNET_TEST_BINARY", &binary);
        let guard = pin_server(&mut child)?.unwrap();
        let copy = guard.path().join(binary.file_name().unwrap());
        assert!(
            child
                .get_envs()
                .any(|(k, v)| k == "CARNET_TEST_BINARY" && v == Some(copy.as_os_str()))
        );
        std::fs::write(binary, b"sqlite")?;
        assert_eq!(std::fs::read(&copy)?, b"postgres,s3");
        drop(guard);
        assert!(!copy.exists());
        Ok(())
    }

    #[test]
    fn lightweight_suites_need_neither_a_server_nor_an_app_checkout() {
        assert!(!needs_server(&[Suite::Alerts, Suite::Retention]));
        assert!(needs_server(&[]));
        assert!(needs_server(&[Suite::Alerts, Suite::RestoreGuard]));
    }

    #[test]
    fn nested_drills_use_the_requested_runner_across_working_directories() -> Result<()> {
        let runner = Path::new("custom directory/xtask");
        let child = command(
            Task::Backup {
                suites: vec![Suite::Alerts],
            },
            runner,
        )?;
        let requested = std::path::absolute(runner)?;
        assert!(
            child
                .get_envs()
                .any(|(k, v)| k == "CARNET_XTASK" && v == Some(requested.as_os_str()))
        );
        assert!(child.get_args().any(|arg| arg == "tests.test_alerts"));
        assert!(!child.get_envs().any(|(k, _)| k == "CARNET_TEST_BINARY"));
        Ok(())
    }
}
