use super::*;
use serde_json::json;
use std::{cell::RefCell, collections::VecDeque};

fn release() -> Release {
    Release {
        repo: "example/test".into(),
        reference: "v1".into(),
        sha: "abc".into(),
        server: "https://github.com".into(),
    }
}

// Every request must be accounted for. A second dispatch in response to
// a read error or a failed signing job is a test failure.
#[derive(Default)]
struct Script {
    replies: RefCell<VecDeque<(String, Result<Value>)>>,
    waits: RefCell<Vec<u64>>,
}

impl Api for Script {
    fn request(&self, args: &[&str]) -> Result<Value> {
        let (expected, response) = self
            .replies
            .borrow_mut()
            .pop_front()
            .expect("unexpected request");
        assert_eq!(args.join(" "), expected);
        response
    }
    fn wait(&self, seconds: u64) {
        self.waits.borrow_mut().push(seconds);
    }
}

impl Script {
    fn expect(&mut self, args: &str, response: Result<Value>) {
        self.replies.get_mut().push_back((args.into(), response));
    }

    fn dispatch(&mut self, id: u64) {
        self.expect("-H X-GitHub-Api-Version: 2026-03-10 repos/example/test/actions/workflows/release.yml/dispatches -f ref=v1 -F inputs[mac_only]=true", Ok(json!({"workflow_run_id":id})));
    }

    fn complete(&mut self, id: u64, result: &str) {
        self.expect(
            &format!("repos/example/test/actions/runs/{id}"),
            Ok(json!({"head_sha":"abc", "status":"completed", "conclusion":result})),
        );
    }

    fn failed(&mut self, id: u64, job: Value, message: Option<&str>) {
        self.complete(id, "failure");
        self.expect(
            &format!("repos/example/test/actions/runs/{id}/jobs"),
            Ok(json!({"jobs":[job]})),
        );
        if let Some(msg) = message {
            self.expect(
                "repos/example/test/check-runs/42/annotations",
                Ok(json!([{"message": msg}])),
            );
        }
    }

    fn start_and_join(&self) -> Result<u64> {
        let id = release().dispatch(self)?;
        assert_eq!(id, 1);
        let result = release().join(self, id);
        assert!(self.replies.borrow().is_empty());
        result
    }
}

fn unassigned() -> Value {
    json!({"id":42, "name":"macos", "conclusion":"cancelled", "runner_id":0, "steps":[]})
}

#[test]
fn release_writes_require_the_live_tag_to_resolve_to_the_built_commit() {
    let path = "repos/example/test/git/ref/tags/v1";
    let object = |kind: &str, sha: &str| Ok(json!({"object": {"type": kind, "sha": sha}}));
    let check = |api: &Script| check_tag(api, "example/test", "v1", "built");
    let mut script = Script::default();
    script.expect(path, object("commit", "built"));
    check(&script).unwrap();
    script.expect(path, object("tag", "outer"));
    script.expect("repos/example/test/git/tags/outer", object("tag", "inner"));
    script.expect(
        "repos/example/test/git/tags/inner",
        object("commit", "built"),
    );
    check(&script).unwrap();
    for result in [
        object("commit", "moved"),
        object("tree", "built"),
        Err(anyhow::anyhow!("tag gone")),
    ] {
        script.expect(path, result);
        assert!(check(&script).is_err());
    }
    script.expect(path, object("tag", "cycle"));
    script.expect("repos/example/test/git/tags/cycle", object("tag", "cycle"));
    assert!(check(&script).is_err());
    assert!(script.replies.borrow().is_empty());
}

#[test]
fn selects_the_successful_run_and_stops_after_six_misses() {
    for misses in [0, 3, 5, 6] {
        let mut script = Script::default();
        for id in 1..=misses {
            script.dispatch(id);
            script.failed(id, unassigned(), Some("The job was not acquired by Runner of type hosted even after multiple attempts"));
        }
        if misses < 6 {
            script.dispatch(misses + 1);
            script.complete(misses + 1, "success");
            assert_eq!(script.start_and_join().unwrap(), misses + 1);
        } else {
            assert!(
                script
                    .start_and_join()
                    .unwrap_err()
                    .to_string()
                    .contains("6 attempts")
            );
        }
    }
}

#[test]
fn never_retries_a_cancellation_assigned_runner_started_step_or_signing_failure() {
    let mut script = Script::default();
    script.dispatch(1);
    script.complete(1, "cancelled");
    script.expect(
        "repos/example/test/actions/runs/1/jobs",
        Ok(json!({"jobs":[unassigned()]})),
    );
    script.expect(
        "repos/example/test/check-runs/42/annotations",
        Ok(json!([{"message":"The run was canceled."}])),
    );
    assert!(script.start_and_join().is_err());

    for (key, value) in [
        ("runner_id", json!(123)),
        ("steps", json!([{"name":"Build"}])),
        ("conclusion", json!("failure")),
        ("steps", Value::Null),
    ] {
        let mut script = Script::default();
        script.dispatch(1);
        let mut job = unassigned();
        job[key] = value;
        script.failed(1, job, None);
        assert!(script.start_and_join().is_err());
    }
}

#[test]
fn rejects_moved_refs_and_invalid_dispatch_ids() {
    let mut script = Script::default();
    script.dispatch(1);
    script.expect(
        "repos/example/test/actions/runs/1",
        Ok(json!({"head_sha":"def","status":"completed","conclusion":"success"})),
    );
    assert!(script.start_and_join().is_err());
    script.dispatch(0);
    assert!(release().dispatch(&script).is_err());
    for bad in ["", "-1", "+1", "0", "01", " 1"] {
        assert!(run_id(bad).is_err());
    }
}

#[test]
fn retries_reads_without_dispatching_again() {
    let mut script = Script::default();
    script.dispatch(1);
    for _ in 0..3 {
        script.expect(
            "repos/example/test/actions/runs/1",
            Err(anyhow::anyhow!("not yet visible")),
        );
    }
    script.expect(
        "repos/example/test/actions/runs/1",
        Ok(json!({"head_sha":"abc","status":"queued"})),
    );
    script.complete(1, "success");
    assert_eq!(script.start_and_join().unwrap(), 1);
    assert_eq!(script.waits.into_inner(), [2, 4, 8, 30]);
}

#[test]
fn only_reuses_recent_successful_pr_merges_from_the_same_repository() {
    let now = "2026-05-19T10:00:00Z".parse().unwrap();
    let sha = "c".repeat(40);
    let run = json!({"conclusion":"success", "created_at":"2026-05-19T08:00:00Z",
        "display_title":format!("PR #1 @ {sha}"), "head_repository":{"full_name":"example/test"}});
    assert_eq!(green_merge(&run, "example/test", now), Some(sha.as_str()));
    assert_eq!(green_merge(&run, "fork/test", now), None);
    for (key, value) in [
        ("created_at", "2026-05-18T10:00:00Z"),
        ("created_at", "bogus"),
        ("conclusion", "failure"),
        ("display_title", "PR #1 @ abc"),
    ] {
        let mut other = run.clone();
        other[key] = json!(value);
        assert_eq!(green_merge(&other, "example/test", now), None);
    }
    let commit = json!({"tree":{"sha":"tree"}, "parents":[{"sha":"base"},{"sha":"head"}]});
    assert!(same_merge(&commit, "tree", ["base", "head"]));
    assert!(!same_merge(&commit, "other", ["base", "head"]));
    assert!(!same_merge(&commit, "tree", ["head", "base"]));
    assert!(!same_merge(&commit, "tree", ["base", "other"]));
}

#[test]
fn real_merge_checks_cache_inputs_before_querying_the_exact_pr_run() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let checkout = dir.path();
    let git = |args: &[&str]| {
        git(checkout)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .read()
    };
    // Plumbing commands keep the fixture independent of default branches,
    // merge strategies and user signing configuration.
    git(&["init", "--quiet", "--template="])?;
    let empty = git(&["write-tree"])?;
    let base = git(&["commit-tree", &empty, "-m", "base"])?;
    std::fs::create_dir(checkout.join("xtask"))?;
    std::fs::write(checkout.join("xtask/Cargo.lock"), "updated")?;
    git(&["add", "-f", "xtask/Cargo.lock"])?;
    let tree = git(&["write-tree"])?;
    let head = git(&["commit-tree", &tree, "-m", "head"])?;
    let merge = git(&[
        "commit-tree",
        &tree,
        "-p",
        &base,
        "-p",
        &head,
        "-m",
        "merge",
    ])?;
    git(&["update-ref", "HEAD", &merge])?;

    let mut script = Script::default();
    let check = |api: &Script, path: &str| {
        tested_tree(api, checkout, "example/test", "ci.yml", &[path.into()])
    };
    assert_eq!(check(&script, "xtask/Cargo.lock")?, None);

    let tested = "a".repeat(40);
    let url = "https://github.com/example/test/actions/runs/123";
    script.expect(
        &format!("repos/example/test/actions/workflows/ci.yml/runs?event=pull_request&head_sha={head}&per_page=1"),
        Ok(json!({"workflow_runs":[{
            "conclusion":"success", "head_repository":{"full_name":"example/test"},
            "created_at":Timestamp::now().to_string(), "html_url":url,
            "display_title":format!("PR #42 @ {tested}")
        }]})),
    );
    script.expect(
        &format!("repos/example/test/git/commits/{tested}"),
        Ok(json!({"tree":{"sha":tree}, "parents":[{"sha":base},{"sha":head}]})),
    );
    assert_eq!(check(&script, "Cargo.lock")?.as_deref(), Some(url));
    assert!(script.replies.borrow().is_empty());
    Ok(())
}
