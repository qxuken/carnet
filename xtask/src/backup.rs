//! The Rust CLI owns the command schema. The Python library owns archive
//! formats, publication, monitoring and all storage operations.
use crate::{process::handoff, root};
use anyhow::Result;
use clap::{Args, Subcommand};
use serde::Serialize;
use std::path::PathBuf;
use std::process::Command;

#[derive(Args, Serialize)]
pub struct Source {
    /// Local backup repository or empty recovery destination.
    pub repository: PathBuf,
    /// Compare with an independently recorded SHA-256.
    #[arg(long, value_parser = manifest)]
    pub expect_manifest: Option<String>,
}

fn manifest(s: &str) -> Result<String, String> {
    if s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        Ok(s.to_owned())
    } else {
        Err("expected a lowercase SHA-256 digest".into())
    }
}

#[derive(Args, Serialize)]
pub struct Generation {
    #[command(flatten)]
    #[serde(flatten)]
    pub source: Source,
    /// Choose a specific generation instead of the current one.
    #[arg(long)]
    pub generation: Option<String>,
}

#[derive(Args, Serialize)]
pub struct Check {
    #[command(flatten)]
    #[serde(flatten)]
    pub selection: Generation,
    /// Fail on stale or future-dated copies.
    #[arg(long)]
    pub max_age_hours: Option<u32>,
}

#[derive(Args, Serialize)]
pub struct Receipt {
    #[command(flatten)]
    #[serde(flatten)]
    pub source: Source,
    /// Independent record of the immutable object versions.
    #[arg(long)]
    pub receipt: PathBuf,
}

#[derive(Subcommand, Serialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum Task {
    /// Capture PostgreSQL and S3, drill a restore, then advance last-good.
    #[serde(rename = "backup")]
    Capture {
        repository: PathBuf,
        /// Require verified encrypted Restic publication.
        #[arg(long)]
        offsite: bool,
        /// Include server keys from this data directory.
        #[arg(long)]
        server_data: Option<PathBuf>,
    },
    /// Check the archive inventory and local file checksums.
    Verify(Check),
    /// Rehearse a local restore against disposable services.
    Drill(Check),
    /// List verified generations in Restic.
    ListOffsite,
    /// Download, verify and rehearse a Restic restore.
    CheckOffsite(Check),
    /// Recover a Restic generation into an empty repository.
    Recover(Generation),
    /// Install on empty PostgreSQL and S3 targets.
    Restore {
        #[command(flatten)]
        #[serde(flatten)]
        selection: Generation,
        /// New server data directory for the recovered keys.
        #[arg(long)]
        server_data: Option<PathBuf>,
    },
    /// Preview retirement of verified old generations.
    Rotate {
        repository: PathBuf,
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u32).range(2..))]
        keep: u32,
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..))]
        days: u32,
        /// Select remote instead of local copies.
        #[arg(long)]
        remote: bool,
        /// Actually remove the selected generations.
        #[arg(long)]
        apply: bool,
    },
    /// Publish an age-encrypted archive under S3 Object Lock.
    Seal {
        #[command(flatten)]
        #[serde(flatten)]
        pin: Receipt,
        /// File with at least two distinct public age recipients.
        #[arg(long)]
        recipients: PathBuf,
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=36500))]
        days: u32,
        #[arg(long)]
        max_age_hours: Option<u32>,
    },
    /// Check pinned versions, ciphertext and remaining retention.
    CheckSeal {
        #[command(flatten)]
        #[serde(flatten)]
        pin: Receipt,
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=36500))]
        days: u32,
        #[arg(long)]
        max_age_hours: Option<u32>,
    },
    /// Decrypt a pinned archive into an empty repository.
    Unseal {
        #[command(flatten)]
        #[serde(flatten)]
        pin: Receipt,
        /// Custodian's offline age identity file.
        #[arg(long)]
        identity: PathBuf,
    },
}

/// Leave the caller's working directory intact for relative paths. Neither
/// Cargo nor a writable checkout is needed for the prebuilt runner.
pub fn command(task: &Task) -> Result<Command> {
    let mut python = Command::new("python3");
    python
        .args(["-I", "-B"])
        .arg(root().join("xtask/python"))
        .arg(serde_json::to_string(task)?);
    Ok(python)
}

pub fn run(task: Task) -> Result<()> {
    handoff(command(&task)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use serde_json::{Value, json};

    #[derive(Parser)]
    struct Backup {
        #[command(subcommand)]
        task: Task,
    }

    /// Inspect exactly what the runtime receives without starting a job.
    fn job(args: &[&str]) -> Result<Value> {
        let task =
            Backup::try_parse_from(std::iter::once("backup").chain(args.iter().copied()))?.task;
        let cmd = command(&task)?;
        let arg = cmd.get_args().last().unwrap().to_str().unwrap();
        Ok(serde_json::from_str(arg)?)
    }

    #[test]
    fn retirement_is_an_explicit_operation() -> Result<()> {
        assert_eq!(
            job(&["rotate", "local repository"])?,
            json!({"action":"rotate","repository":"local repository","keep":7,"days":30,"apply":false,"remote":false})
        );
        assert!(job(&["rotate", "repo", "--keep", "1", "--apply"]).is_err());
        assert!(job(&["rotate", "repo", "--days", "0"]).is_err());
        assert!(job(&["verify", "repo", "--apply"]).is_err());
        assert!(job(&["capture", "repo", "--remote"]).is_err());
        Ok(())
    }

    #[test]
    fn scheduled_jobs_preserve_paths_and_monitor_names() -> Result<()> {
        assert_eq!(
            job(&["capture", "repo", "--server-data", "a b", "--offsite"])?,
            json!({"action":"backup","repository":"repo","offsite":true,"server_data":"a b"})
        );
        assert_eq!(job(&["list-offsite"])?, json!({"action":"list-offsite"}));
        let pin = "d".repeat(64);
        assert_eq!(
            job(&[
                "check-offsite",
                "repo",
                "--generation",
                "older",
                "--expect-manifest",
                &pin,
                "--max-age-hours",
                "36"
            ])?,
            json!({"action":"check-offsite","repository":"repo","generation":"older","expect_manifest":pin,"max_age_hours":36})
        );
        assert!(job(&["recover", "repo", "--expect-manifest", "short"]).is_err());
        Ok(())
    }

    #[test]
    fn seal_and_recovery_keys_cannot_be_interchanged() -> Result<()> {
        assert!(job(&["unseal", "repo", "--receipt", "r", "--recipients", "pub"]).is_err());
        assert!(job(&["seal", "repo", "--receipt", "r", "--identity", "key"]).is_err());
        assert!(job(&["check-seal", "repo"]).is_err());
        assert_eq!(
            job(&["seal", "repo", "--receipt", "r", "--recipients", "pub"])?["days"],
            30
        );
        assert_eq!(job(&["check-seal", "repo", "--receipt", "r"])?["days"], 1);
        assert!(job(&["check-seal", "repo", "--receipt", "r", "--days", "0"]).is_err());
        Ok(())
    }
}
