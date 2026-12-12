//! BRW-3ECXCH regression coverage.
//!
//! `wt merge` on the `push_to_origin` path with `on_diverged_remote =
//! "remote-squash"` used to squash-merge the PR's REMOTE head even when local
//! HEAD carried commits the remote lacked, silently dropping them. These tests
//! drive the real `wt merge` against a local bare origin and a mock `gh`:
//!
//! 1. A remote head whose tree differs from local HEAD is refused before any
//!    GitHub merge call, naming the unpushed commits.
//! 2. A diverged remote with an equal tree (local squash of the same content)
//!    still merges, and the merge is bound to the remote head sha.
//! 3. Every path binds the merge to the head sha via the `sha` parameter.
//! 4. A squash commit that dropped gated content fails the command loudly, issues
//!    no DELETE and keeps the local worktree.
//! 5. HTTP 409 (head moved) reports that nothing was merged; other failures
//!    (a timeout on PR #1409) are not mistaken for it.
//! 6. An equal-tree remote head based on an older target is refused before gh.
//! 7. A failed branch DELETE is not swallowed; the restack path binds and
//!    verifies; verify runs between the PUT and the DELETE.
//!
//! The mock `gh` records every call (`MOCK_CALL_LOG`), and `GIT_TRACE` is pointed
//! at the same file so the order of wt's git reads relative to gh calls is
//! observable. Nothing reaches GitHub.

use crate::common::{
    TestRepo,
    mock_commands::{MockConfig, MockResponse},
    repo, workspace_bin,
};
use rstest::rstest;
use std::path::{Path, PathBuf};
use std::process::Output;

const MERGE_CONFIG: &str = r#"
[merge]
push_to_origin = true
on_diverged_remote = "remote-squash"
auto_open_pr_if_missing = false
"#;

const RESTACK_CONFIG: &str = r#"
[merge]
push_to_origin = true
on_diverged_remote = "restack"
auto_open_pr_if_missing = false
"#;

/// A repo with a bare origin, a pushed `feature` worktree (commit A) and a mock
/// `gh` whose PR list returns PR 17.
struct Scenario {
    repo: TestRepo,
    wt: PathBuf,
    call_log: PathBuf,
}

/// Responses of the mock `gh` that tests vary.
struct MockGh {
    /// Open PR number returned by `gh pr list`.
    pr: u32,
    put: MockResponse,
    delete: MockResponse,
}

impl Default for MockGh {
    fn default() -> Self {
        Self {
            pr: 17,
            put: MockResponse::exit(1),
            delete: MockResponse::exit(0),
        }
    }
}

fn scenario(repo: TestRepo) -> Scenario {
    scenario_with_config(repo, MERGE_CONFIG)
}

fn scenario_with_config(mut repo: TestRepo, config: &str) -> Scenario {
    repo.setup_remote("main");
    repo.write_test_config(config);
    let wt = repo.add_worktree_with_commit("feature", "f.txt", "v1", "commit A");
    repo.run_git_in(&wt, &["push", "-u", "origin", "feature"]);
    repo.setup_mock_gh();
    let call_log = repo.home_path().join("gh-calls.log");
    Scenario { repo, wt, call_log }
}

impl Scenario {
    /// Write the mock `gh`: PR 17 is open; the merge PUT answers `put`.
    fn mock_gh(&self, put: MockResponse) {
        self.mock_gh_with(MockGh {
            put,
            ..MockGh::default()
        });
    }

    fn mock_gh_with(&self, gh: MockGh) {
        // A dangling mock symlink makes PATH lookup fall through to the REAL gh.
        assert!(
            workspace_bin("mock-stub").exists(),
            "mock-stub is not built; run `cargo build -p mock-stub` (a missing stub would \
fall through to the real gh)"
        );
        MockConfig::new("gh")
            .version("gh version 2.0.0 (mock)")
            .command("auth", MockResponse::exit(0))
            .command("pr list", MockResponse::output(&format!("{}\n", gh.pr)))
            .command("pr close", MockResponse::exit(0))
            .command(
                "pr create",
                MockResponse::output("https://github.com/o/r/pull/18\n"),
            )
            .command("api -X PUT", gh.put)
            .command("api -X DELETE", gh.delete)
            .command("_default", MockResponse::exit(1))
            .write(self.repo.mock_bin_path().expect("mock bin dir"));
    }

    fn git(&self, args: &[&str]) -> String {
        self.repo.git_output(args)
    }

    fn git_in_wt(&self, args: &[&str]) -> String {
        let mut full = vec!["-C", self.wt.to_str().unwrap()];
        full.extend_from_slice(args);
        self.repo.git_output(&full)
    }

    /// Create a commit with `tree` on top of `main` and publish it as
    /// `origin/main`, standing in for the squash commit GitHub would create.
    fn seed_squash_commit(&self, tree: &str) -> String {
        let main = self.git(&["rev-parse", "main"]);
        let sha = self.git(&["commit-tree", tree, "-p", &main, "-m", "squash"]);
        self.repo
            .run_git(&["push", "origin", &format!("{sha}:refs/heads/main")]);
        sha
    }

    /// `wt merge` keeping the worktree (`--no-remove`).
    fn merge(&self) -> Output {
        self.run_merge(&["--no-remove"])
    }

    /// `wt merge` that removes the worktree after a successful merge.
    fn merge_removing(&self) -> Output {
        self.run_merge(&[])
    }

    fn run_merge(&self, extra: &[&str]) -> Output {
        self.repo
            .wt_command()
            .args(["merge", "main", "--yes", "--no-hooks"])
            .args(extra)
            .env("MOCK_CALL_LOG", &self.call_log)
            .env("GIT_TRACE", &self.call_log)
            .current_dir(&self.wt)
            .output()
            .expect("wt merge")
    }

    /// Every raw line of the shared log: mock `gh` argv as JSON arrays and
    /// `GIT_TRACE` lines, in the order they were appended.
    fn log_lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.call_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Every recorded `gh` call as its argv.
    fn calls(&self) -> Vec<Vec<String>> {
        self.log_lines()
            .iter()
            .filter(|l| l.starts_with('['))
            .map(|l| serde_json::from_str(l).expect("call log line is a JSON array"))
            .collect()
    }

    fn put_call(&self) -> Option<Vec<String>> {
        self.calls()
            .into_iter()
            .find(|c| c.contains(&"PUT".to_string()))
    }

    fn has_delete(&self) -> bool {
        self.calls()
            .iter()
            .any(|c| c.contains(&"DELETE".to_string()))
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn sha_arg(call: &[String]) -> Option<&str> {
    call.iter().find_map(|a| a.strip_prefix("sha="))
}

/// Recreate the branch the way the incident did: back to main, commit A redone
/// under a new sha, plus commits B and C the remote never saw.
fn recreate_with_unpushed_commits(s: &Scenario) {
    s.repo.run_git_in(&s.wt, &["reset", "--hard", "main"]);
    s.repo
        .commit_in_worktree(&s.wt, "f.txt", "v1", "commit A recreated");
    s.repo
        .commit_in_worktree(&s.wt, "b.txt", "b", "commit B unpushed");
    s.repo
        .commit_in_worktree(&s.wt, "c.txt", "c", "commit C unpushed");
}

#[rstest]
fn incident_refuses_and_never_puts(repo: TestRepo) {
    let s = scenario(repo);
    recreate_with_unpushed_commits(&s);
    s.mock_gh(MockResponse::output("0".repeat(40).as_str()));
    let origin_main_before = s.git(&["rev-parse", "origin/main"]);
    let origin_feature_before = s.git(&["rev-parse", "origin/feature"]);

    let out = s.merge();

    assert!(
        !out.status.success(),
        "must refuse; stderr: {}",
        stderr(&out)
    );
    let err = stderr(&out);
    assert!(err.contains("commit B unpushed"), "names B: {err}");
    assert!(err.contains("commit C unpushed"), "names C: {err}");
    assert!(err.contains("restack"), "recovery named: {err}");
    assert!(
        s.put_call().is_none(),
        "no merge PUT may be made: {:?}",
        s.calls()
    );
    assert!(!s.has_delete(), "no DELETE: {:?}", s.calls());
    assert_eq!(s.git(&["rev-parse", "origin/main"]), origin_main_before);
    assert_eq!(
        s.git(&["rev-parse", "origin/feature"]),
        origin_feature_before
    );
}

#[rstest]
fn equal_tree_diverged_merges_bound_to_remote_sha(repo: TestRepo) {
    let s = scenario(repo);
    // Remote: A then B. Local: one squashed commit with the same final tree.
    s.repo.commit_in_worktree(&s.wt, "b.txt", "b", "commit B");
    s.repo.run_git_in(&s.wt, &["push", "origin", "feature"]);
    let remote_head = s.git_in_wt(&["rev-parse", "origin/feature"]);
    s.repo.run_git_in(&s.wt, &["reset", "--soft", "main"]);
    s.repo.run_git_in(&s.wt, &["commit", "-m", "squashed A+B"]);
    let local_head = s.git_in_wt(&["rev-parse", "HEAD"]);
    assert_ne!(remote_head, local_head);

    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    s.mock_gh(MockResponse::output(&squash));

    let out = s.merge();

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("RemoteSquashed"), "{}", stderr(&out));
    let put = s.put_call().expect("PUT recorded");
    assert_eq!(
        sha_arg(&put),
        Some(remote_head.as_str()),
        "merge bound to the remote head, not local HEAD: {put:?}"
    );
    assert_ne!(sha_arg(&put), Some(local_head.as_str()));
    let calls = s.calls();
    let put_at = calls.iter().position(|c| c.contains(&"PUT".to_string()));
    let delete_at = calls.iter().position(|c| c.contains(&"DELETE".to_string()));
    assert!(
        put_at.unwrap() < delete_at.expect("DELETE recorded"),
        "{calls:?}"
    );
}

#[rstest]
fn in_sync_put_carries_head_sha(repo: TestRepo) {
    let s = scenario(repo);
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);
    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    s.mock_gh(MockResponse::output(&squash));

    let out = s.merge();

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let put = s.put_call().expect("PUT recorded");
    assert_eq!(sha_arg(&put), Some(head.as_str()), "{put:?}");
    assert!(
        put.windows(2).any(|w| w == ["--jq", ".sha"]),
        "PUT prints the squash sha: {put:?}"
    );
    assert!(s.has_delete(), "branch deleted after verified merge");
}

#[rstest]
fn local_ahead_put_carries_pushed_head_sha(repo: TestRepo) {
    let s = scenario(repo);
    s.repo.commit_in_worktree(&s.wt, "b.txt", "b", "commit B");
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);
    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    s.mock_gh(MockResponse::output(&squash));

    let out = s.merge();

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let put = s.put_call().expect("PUT recorded");
    assert_eq!(
        sha_arg(&put),
        Some(head.as_str()),
        "fast-forward pushed head: {put:?}"
    );
    assert_eq!(s.git(&["rev-parse", "origin/feature"]), head);
}

#[rstest]
fn verify_fails_loudly_on_dropped_content(repo: TestRepo) {
    let s = scenario(repo);
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);
    // GitHub "merged" but the squash commit carries main's tree: f.txt is gone.
    let main_tree = s.git(&["rev-parse", "main^{tree}"]);
    let squash = s.seed_squash_commit(&main_tree);
    s.mock_gh(MockResponse::output(&squash));

    // Without --no-remove a successful merge starts removing the worktree (see
    // success_without_no_remove_starts_worktree_removal), so no removal here
    // measures that the verification error short-circuits the cleanup.
    let out = s.merge_removing();

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains(&squash), "names the squash commit: {err}");
    assert!(err.contains(&head), "names the gated head: {err}");
    assert!(err.contains("f.txt"), "names the dropped file: {err}");
    assert!(
        err.contains("wt did not delete the remote branch")
            && err.contains("GitHub may have, if auto-delete is on"),
        "does not claim the remote branch survives: {err}"
    );
    assert!(
        s.put_call().is_some(),
        "the merge PUT was reached, so verification is what stopped the run: {:?}",
        s.calls()
    );
    assert!(
        !s.has_delete(),
        "no DELETE after failed verification: {:?}",
        s.calls()
    );
    assert!(
        !err.contains("Removing"),
        "no worktree removal started: {err}"
    );
    assert!(Path::new(&s.wt).exists(), "local worktree kept");
}

#[rstest]
fn success_without_no_remove_starts_worktree_removal(repo: TestRepo) {
    // Positive control for the test above: the same flags on a verified merge
    // DO start the worktree removal, so its absence there is meaningful.
    let s = scenario(repo);
    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    s.mock_gh(MockResponse::output(&squash));

    let out = s.merge_removing();

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(s.has_delete());
    assert!(
        stderr(&out).contains("Removing") && stderr(&out).contains("worktree"),
        "removal is announced on success (it runs in the background): {}",
        stderr(&out)
    );
}

#[rstest]
fn verify_runs_between_put_and_delete(repo: TestRepo) {
    let s = scenario(repo);
    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    s.mock_gh(MockResponse::output(&squash));

    let out = s.merge();

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let lines = s.log_lines();
    let put_at = lines
        .iter()
        .position(|l| l.starts_with('[') && l.contains("\"PUT\""))
        .expect("PUT logged");
    let delete_at = lines
        .iter()
        .position(|l| l.starts_with('[') && l.contains("\"DELETE\""))
        .expect("DELETE logged");
    // verify_squash_commit's merge-tree is the only merge-tree after the PUT on
    // this path.
    let verify_at = lines
        .iter()
        .enumerate()
        .skip(put_at)
        .find(|(_, l)| l.contains("merge-tree"))
        .map(|(i, _)| i)
        .expect("verification git read traced after the PUT");
    assert!(
        put_at < verify_at && verify_at < delete_at,
        "expected PUT ({put_at}) < verify ({verify_at}) < DELETE ({delete_at})"
    );
}

#[rstest]
fn non_hex_put_output_fails_naming_the_pr(repo: TestRepo) {
    let s = scenario(repo);
    s.mock_gh(MockResponse::output(""));

    let out = s.merge();

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("PR #17"), "names the PR: {err}");
    assert!(err.contains("may have been merged"), "{err}");
    assert!(s.put_call().is_some(), "PUT reached: {:?}", s.calls());
    assert!(!s.has_delete(), "no DELETE without a squash sha");
}

#[rstest]
fn restack_put_carries_new_branch_head_and_verifies(repo: TestRepo) {
    let s = scenario_with_config(repo, RESTACK_CONFIG);
    recreate_with_unpushed_commits(&s);
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);
    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    s.mock_gh_with(MockGh {
        put: MockResponse::output(&squash),
        ..MockGh::default()
    });

    let out = s.merge();

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("Restacked"), "{}", stderr(&out));
    assert_eq!(
        s.git(&["rev-parse", "origin/feature-v2"]),
        head,
        "-v2 branch pushed from HEAD"
    );
    let put = s.put_call().expect("PUT recorded");
    assert!(
        put.iter().any(|a| a.ends_with("/pulls/18/merge")),
        "replacement PR is merged: {put:?}"
    );
    assert_eq!(
        sha_arg(&put),
        Some(head.as_str()),
        "bound to -v2 head: {put:?}"
    );
    let calls = s.calls();
    let put_at = calls.iter().position(|c| c.contains(&"PUT".to_string()));
    let delete_at = calls.iter().position(|c| c.contains(&"DELETE".to_string()));
    assert!(
        put_at.unwrap() < delete_at.expect("DELETE recorded"),
        "{calls:?}"
    );
}

#[rstest]
fn restack_verify_failure_blocks_delete(repo: TestRepo) {
    let s = scenario_with_config(repo, RESTACK_CONFIG);
    recreate_with_unpushed_commits(&s);
    let main_tree = s.git(&["rev-parse", "main^{tree}"]);
    let squash = s.seed_squash_commit(&main_tree);
    s.mock_gh_with(MockGh {
        put: MockResponse::output(&squash),
        ..MockGh::default()
    });

    let out = s.merge();

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains(&squash), "names the squash commit: {err}");
    assert!(err.contains("failed verification"), "{err}");
    assert!(s.put_call().is_some());
    assert!(!s.has_delete(), "no DELETE: {:?}", s.calls());
}

#[rstest]
fn equal_tree_head_based_on_older_target_refused_before_any_gh_call(repo: TestRepo) {
    let s = scenario(repo);
    // Remote: A, B on main M1. Target then advances to M2 and local is
    // re-squashed onto M2 with the same tree as the remote head.
    s.repo.commit_in_worktree(&s.wt, "b.txt", "b", "commit B");
    s.repo.run_git_in(&s.wt, &["push", "origin", "feature"]);
    s.repo
        .commit_in_worktree(s.repo.root_path(), "m2.txt", "m2", "M2 on main");
    s.repo.run_git(&["push", "origin", "main"]);
    s.repo.run_git_in(&s.wt, &["reset", "--soft", "main"]);
    s.repo
        .run_git_in(&s.wt, &["commit", "-m", "squashed A+B on M2"]);
    assert_eq!(
        s.git_in_wt(&["rev-parse", "HEAD^{tree}"]),
        s.git_in_wt(&["rev-parse", "origin/feature^{tree}"]),
        "the equal-tree guard alone would pass"
    );
    s.mock_gh(MockResponse::output("0".repeat(40).as_str()));
    let origin_main_before = s.git(&["rev-parse", "origin/main"]);
    let origin_feature_before = s.git(&["rev-parse", "origin/feature"]);

    let out = s.merge();

    assert!(
        !out.status.success(),
        "must refuse; stderr: {}",
        stderr(&out)
    );
    let err = stderr(&out);
    assert!(err.contains("refusing to squash-merge"), "{err}");
    assert!(err.contains("older main"), "reason named: {err}");
    assert!(err.contains("restack"), "recovery named: {err}");
    assert!(
        s.calls().iter().all(|c| !c.contains(&"PUT".to_string())),
        "no PUT: {:?}",
        s.calls()
    );
    assert!(!s.has_delete(), "no DELETE: {:?}", s.calls());
    assert_eq!(s.git(&["rev-parse", "origin/main"]), origin_main_before);
    assert_eq!(
        s.git(&["rev-parse", "origin/feature"]),
        origin_feature_before
    );
}

#[rstest]
fn delete_failure_other_than_missing_ref_is_not_swallowed(repo: TestRepo) {
    let s = scenario(repo);
    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    s.mock_gh_with(MockGh {
        put: MockResponse::output(&squash),
        delete: MockResponse::exit(1)
            .with_stderr("gh: Resource not accessible by integration (HTTP 403)"),
        ..MockGh::default()
    });

    let out = s.merge();

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    assert!(
        stderr(&out).contains("delete remote branch"),
        "{}",
        stderr(&out)
    );
    assert!(s.has_delete(), "the DELETE was attempted");
}

#[rstest]
fn delete_of_already_gone_branch_is_tolerated(repo: TestRepo) {
    let s = scenario(repo);
    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    s.mock_gh_with(MockGh {
        put: MockResponse::output(&squash),
        delete: MockResponse::exit(1).with_stderr("gh: Reference does not exist (HTTP 422)"),
        ..MockGh::default()
    });

    let out = s.merge();

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(s.has_delete(), "the DELETE was attempted");
}

#[rstest]
fn put_timeout_on_pr_1409_is_not_reported_as_head_moved(repo: TestRepo) {
    let s = scenario(repo);
    s.mock_gh_with(MockGh {
        pr: 1409,
        put: MockResponse::exit(1).with_stderr(
            "Put \"https://api.github.com/repos/o/repo-409/pulls/1409/merge\": context \
deadline exceeded (Client.Timeout exceeded while awaiting headers)",
        ),
        ..MockGh::default()
    });

    let out = s.merge();

    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(
        !err.contains("nothing was merged") && !err.contains("head moved"),
        "a timeout must not claim nothing was merged: {err}"
    );
    assert!(err.contains("non-success"), "{err}");
    assert!(s.put_call().is_some(), "PUT reached");
    assert!(!s.has_delete());
}

#[rstest]
fn put_409_reports_nothing_merged(repo: TestRepo) {
    let s = scenario(repo);
    s.mock_gh(
        MockResponse::exit(1).with_stderr(
            "gh: Head branch was modified. Review and try the merge again. (HTTP 409)",
        ),
    );

    let out = s.merge();

    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("nothing was merged"), "{err}");
    assert!(err.contains("head moved"), "{err}");
    assert!(!s.has_delete(), "no DELETE after a refused merge");
}
