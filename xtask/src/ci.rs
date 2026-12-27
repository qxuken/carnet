//! CI decisions shared by the workflows and local, network-free tests.
use crate::process::CommandExt;
use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use jiff::Timestamp;
use regex::Regex;
use serde_json::Value;
use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Subcommand)]
pub enum Task {
    /// Check that the current release tag still points to the tested commit.
    CheckTag,
    /// Reuse a recent green PR run only for the identical merge.
    TestedTree {
        workflow: String,
        /// Changes to any of these paths force a fresh run to prime caches.
        paths: Vec<PathBuf>,
    },
    /// Coordinate the signed Mac job independently of the other packages.
    ReleaseMac {
        #[command(subcommand)]
        action: Mac,
    },
}

#[derive(Subcommand)]
pub enum Mac {
    /// Dispatch once and emit run_id to GITHUB_OUTPUT.
    Start,
    /// Wait for the signed build, retrying only unassigned hosted runners.
    Join {
        #[arg(value_parser = run_id)]
        id: u64,
    },
}

fn run_id(s: &str) -> Result<u64, String> {
    if !s.starts_with('0')
        && s.bytes().all(|b| b.is_ascii_digit())
        && let Ok(id) = s.parse()
    {
        return Ok(id);
    }
    Err("expected a positive workflow run ID".into())
}

pub fn run(task: Task) -> Result<()> {
    let repo = env::var("GITHUB_REPOSITORY")?;
    match task {
        Task::CheckTag => check_tag(
            &Gh,
            &repo,
            &env::var("GITHUB_REF_NAME")?,
            &env::var("GITHUB_SHA")?,
        ),
        Task::TestedTree { workflow, paths } => {
            // Reuse is only an optimization. If the comparison cannot be
            // made, leave the output unset and let the normal jobs run.
            match tested_tree(&Gh, &crate::root(), &repo, &workflow, &paths) {
                Ok(Some(url)) => {
                    append(
                        "GITHUB_STEP_SUMMARY",
                        &format!("Same tree and parents as {url}"),
                    )?;
                    append("GITHUB_OUTPUT", "tested=true")?;
                }
                Ok(None) => {}
                Err(e) => eprintln!("Running CI because the comparison failed: {e}"),
            }
            Ok(())
        }
        Task::ReleaseMac { action } => {
            let release = Release {
                repo,
                server: env::var("GITHUB_SERVER_URL")?,
                reference: env::var("GITHUB_REF_NAME")?,
                sha: env::var("GITHUB_SHA")?,
            };
            let id = match action {
                Mac::Start => release.dispatch(&Gh)?,
                Mac::Join { id } => release.join(&Gh, id)?,
            };
            append("GITHUB_OUTPUT", &format!("run_id={id}"))
        }
    }
}

// The tag can move after both builds started. Resolve the live reference,
// including annotated tags, immediately before each release write.
fn check_tag(api: &impl Api, repo: &str, tag: &str, expected: &str) -> Result<()> {
    let mut object = api.request(&[&format!("repos/{repo}/git/ref/tags/{tag}")])?;
    let mut visited = std::collections::HashSet::new();
    while object["object"]["type"] == "tag" {
        let sha = object["object"]["sha"]
            .as_str()
            .context("missing tag SHA")?;
        ensure!(visited.insert(sha.to_owned()), "cyclic release tag");
        object = api.request(&[&format!("repos/{repo}/git/tags/{sha}")])?;
    }
    ensure!(
        object["object"]["type"] == "commit" && object["object"]["sha"] == expected,
        "The release tag moved. Refusing to upload packages."
    );
    Ok(())
}

fn append(variable: &str, line: &str) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(env::var(variable)?)?;
    writeln!(file, "{line}")?;
    Ok(())
}

trait Api {
    fn request(&self, args: &[&str]) -> Result<Value>;
    fn wait(&self, seconds: u64);
}

struct Gh;
impl Api for Gh {
    fn request(&self, args: &[&str]) -> Result<Value> {
        let raw = Command::new("gh").arg("api").args(args).read()?;
        serde_json::from_str(&raw).context("invalid GitHub response")
    }
    fn wait(&self, seconds: u64) {
        std::thread::sleep(Duration::from_secs(seconds));
    }
}

// Ignore repository overrides inherited from a hook or outer worktree.
fn git(checkout: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(checkout)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_COMMON_DIR");
    cmd
}

fn tested_tree(
    api: &impl Api,
    checkout: &Path,
    repo: &str,
    workflow: &str,
    paths: &[PathBuf],
) -> Result<Option<String>> {
    let merge = git(checkout)
        .args(["show", "-s", "--format=%T %P", "HEAD"])
        .read()?;
    let fields: Vec<_> = merge.split_whitespace().collect();
    let [tree, base, head] = fields.as_slice() else {
        return Ok(None);
    };
    if !paths.is_empty()
        && !git(checkout)
            .args(["diff", "--quiet", "HEAD^1", "HEAD", "--"])
            .args(paths)
            .status()?
            .success()
    {
        return Ok(None);
    }
    let path = format!(
        "repos/{repo}/actions/workflows/{workflow}/runs?event=pull_request&head_sha={head}&per_page=1"
    );
    let response = api.request(&[&path])?;
    let run = &response["workflow_runs"][0];
    let Some(commit) = green_merge(run, repo, Timestamp::now()) else {
        return Ok(None);
    };
    // GitHub tested the synthetic merge, not the PR head. The actual
    // merge's tree and *both ordered parents* must be identical.
    let tested = api.request(&[&format!("repos/{repo}/git/commits/{commit}")])?;
    if same_merge(&tested, tree, [base, head]) {
        return Ok(run["html_url"].as_str().map(str::to_owned));
    }
    Ok(None)
}

fn green_merge<'a>(run: &'a Value, repo: &str, now: Timestamp) -> Option<&'a str> {
    if run["conclusion"] != "success" || run["head_repository"]["full_name"] != repo {
        return None;
    }
    let created: Timestamp = run["created_at"].as_str()?.parse().ok()?;
    if !(0..86_400).contains(&(now.as_second() - created.as_second())) {
        return None;
    }
    let title = Regex::new(r"^PR #[0-9]+ @ ([0-9a-f]{40})$").unwrap();
    Some(
        title
            .captures(run["display_title"].as_str()?)?
            .get(1)?
            .as_str(),
    )
}

fn same_merge(commit: &Value, tree: &str, parents: [&str; 2]) -> bool {
    commit["tree"]["sha"] == tree
        && commit["parents"].as_array().is_some_and(|actual| {
            actual.len() == parents.len()
                && actual
                    .iter()
                    .zip(parents)
                    .all(|(parent, sha)| parent["sha"] == sha)
        })
}

struct Release {
    repo: String,
    server: String,
    reference: String,
    sha: String,
}

impl Release {
    fn dispatch(&self, api: &impl Api) -> Result<u64> {
        // A dispatch may already have succeeded even if its response
        // went missing. Repeating the request could start two signing jobs.
        let response = api.request(&[
            "-H",
            "X-GitHub-Api-Version: 2026-03-10",
            &format!(
                "repos/{}/actions/workflows/release.yml/dispatches",
                self.repo
            ),
            "-f",
            &format!("ref={}", self.reference),
            "-F",
            "inputs[mac_only]=true",
        ])?;
        let id = response["workflow_run_id"]
            .as_u64()
            .filter(|&id| id > 0)
            .context("missing workflow run ID")?;
        println!("Mac build: {}/{}/actions/runs/{id}", self.server, self.repo);
        Ok(id)
    }

    fn wait_for_run(&self, api: &impl Api, id: u64) -> Result<String> {
        let path = format!("repos/{}/actions/runs/{id}", self.repo);
        loop {
            // A just-dispatched run can take a few seconds to become readable.
            let mut delays = [2, 4, 8].into_iter();
            let run = loop {
                match api.request(&[&path]) {
                    Ok(run) => break run,
                    Err(e) => match delays.next() {
                        Some(delay) => api.wait(delay),
                        None => return Err(e),
                    },
                }
            };
            ensure!(
                run["head_sha"] == self.sha,
                "The release ref moved. Refusing to mix commits."
            );
            match run["status"].as_str().context("missing workflow status")? {
                "completed" => {
                    return Ok(run["conclusion"]
                        .as_str()
                        .context("missing workflow result")?
                        .to_owned());
                }
                _ => api.wait(30),
            }
        }
    }

    fn unassigned(&self, api: &impl Api, id: u64) -> Result<bool> {
        let result = api.request(&[&format!("repos/{}/actions/runs/{id}/jobs", self.repo)])?;
        let mut jobs = result["jobs"]
            .as_array()
            .context("missing workflow jobs")?
            .iter()
            .filter(|j| j["name"] == "macos");
        let Some(job) = jobs.next() else {
            return Ok(false);
        };
        if jobs.next().is_some()
            || job["conclusion"] != "cancelled"
            || job["runner_id"] != 0
            || !job["steps"].as_array().is_some_and(Vec::is_empty)
        {
            return Ok(false);
        }
        // Cancellation alone might be a user action.
        let job_id = job["id"]
            .as_u64()
            .filter(|&id| id > 0)
            .context("missing job ID")?;
        let annotations = api.request(&[&format!(
            "repos/{}/check-runs/{job_id}/annotations",
            self.repo
        )])?;
        Ok(annotations
            .as_array()
            .context("missing annotations")?
            .iter()
            .any(|a| {
                a["message"]
                    .as_str()
                    .is_some_and(|s| s.contains("job was not acquired by Runner of type hosted"))
            }))
    }

    fn join(&self, api: &impl Api, mut id: u64) -> Result<u64> {
        const ATTEMPTS: u8 = 6;
        for attempt in 1..=ATTEMPTS {
            let result = self.wait_for_run(api, id)?;
            match result.as_str() {
                "success" => return Ok(id),
                "failure" | "cancelled" if self.unassigned(api, id)? => {}
                _ => bail!("Mac run {id} ended with {result}"),
            }
            ensure!(
                attempt < ATTEMPTS,
                "GitHub could not allocate a Mac in {ATTEMPTS} attempts. Last run: {id}"
            );
            println!(
                "::warning::GitHub could not allocate a Mac for run {id}. Starting attempt {} of {ATTEMPTS}.",
                attempt + 1
            );
            id = self.dispatch(api)?;
        }
        unreachable!()
    }
}

#[cfg(test)]
mod tests;
