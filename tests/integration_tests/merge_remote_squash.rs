//! `wt merge` on the `push_to_origin` path, driven against a local bare origin
//! and a mock `gh`:
//!
//! 1. A commit on origin's branch that local HEAD lacks (origin ahead, diverged,
//!    or an equal-tree empty commit) stops the merge before gating and again
//!    during reconciliation: it names the commits, says to `git pull`, and posts,
//!    merges, deletes and restacks nothing. wt never folds such a commit in.
//! 2. Every merge binds the PUT to the pushed head sha via the `sha` parameter.
//! 3. A squash commit that dropped gated content fails the command loudly, issues
//!    no DELETE and keeps the local worktree.
//! 4. HTTP 409 (head moved) reports that nothing was merged; other failures
//!    (a timeout on PR #1409) are not mistaken for it.
//! 5. A failed branch DELETE is not swallowed; verify runs between the PUT and
//!    the DELETE.
//! 6. Publishing is the default for a github.com origin (human or agent), a
//!    non-GitHub origin or `push_to_origin = false` merges locally, and `gh` must
//!    be authenticated before anything is pushed.
//! 7. The gates run on a head that contains origin's target: a moved target is
//!    rebased onto and the gates re-run (at most 3 runs), and `wt/pre-merge` is
//!    posted on the pushed head before the squash-merge PUT.
//! 8. A ruleset refusal of the PUT names its cause and the remedy, and says
//!    whether wt posted the status.
//! 9. A branch already on origin is updated by merging the moved target in (a
//!    fast-forward push), never by a rewrite; a conflict stops cleanly.
//! 10. The base check reads what it just fetched, even when `remote.origin.fetch`
//!     omits the target.
//! 11. The PR title/body and the squash-merge message come from the branch's own
//!     commits measured against `origin/<target>`, never a stale local target; a
//!     single non-merge commit passes its own subject and body explicitly, and a
//!     merge commit that brought the target in is not counted.
//! 13. A published merge still runs project post-merge hooks (BRW-XZZCYC): the
//!     provider squash-merge is not a reason to return early before them.
//!
//! 12. A re-run after the target advanced skips only the project gates that
//!     declare their paths (`[pre-merge-paths]`) when no brought-in path matches
//!     one; undeclared, unnamed and user gates, renames into or out of a declared
//!     path and a changed `.config/wt.toml` re-run; a bad declaration fails
//!     before any gate runs. The declarations come from the target's committed
//!     config, so a branch that narrows, adds or removes the section changes
//!     nothing for its own merge.
//!
//! The mock `gh` publishes the squash it reports to origin's target as a side
//! effect of the merge PUT, as GitHub does, and the squash commit exists nowhere
//! else beforehand: post-merge verification only passes when wt really fetched it.
//!
//! The mock `gh` records every call (`MOCK_CALL_LOG`), and `GIT_TRACE` is pointed
//! at the same file so the order of wt's git reads relative to gh calls is
//! observable. Nothing reaches GitHub.

use crate::common::{
    TestRepo,
    mock_commands::{MockConfig, MockResponse},
    repo, wait_for_file_content, workspace_bin,
};
use rstest::rstest;
use std::path::{Path, PathBuf};
use std::process::Output;

const MERGE_CONFIG: &str = r#"
[merge]
push_to_origin = true
auto_open_pr_if_missing = false
"#;

/// A repo with a bare origin, a pushed `feature` worktree (commit A) and a mock
/// `gh` whose PR list returns PR 17.
pub(super) struct Scenario {
    pub(super) repo: TestRepo,
    pub(super) wt: PathBuf,
    pub(super) call_log: PathBuf,
}

/// Responses of the mock `gh` that tests vary.
pub(super) struct MockGh {
    /// Open PR number returned by `gh pr list`; `None` means no PR is open.
    pr: Option<u32>,
    /// `gh auth status`.
    auth: MockResponse,
    /// The `wt/pre-merge` commit status POST.
    post: MockResponse,
    put: MockResponse,
    delete: MockResponse,
    /// Whether the merge PUT also publishes the squash sha it reports to origin's
    /// target, as GitHub does. Off only to prove that verification needs it.
    publish_squash: bool,
}

impl Default for MockGh {
    fn default() -> Self {
        Self {
            pr: Some(17),
            auth: MockResponse::exit(0),
            post: MockResponse::exit(0),
            put: MockResponse::exit(1),
            delete: MockResponse::exit(0),
            publish_squash: true,
        }
    }
}

fn scenario(mut repo: TestRepo) -> Scenario {
    repo.setup_remote("main");
    repo.write_test_config(MERGE_CONFIG);
    let wt = repo.add_worktree_with_commit("feature", "f.txt", "v1", "commit A");
    repo.run_git_in(&wt, &["push", "-u", "origin", "feature"]);
    repo.setup_mock_gh();
    let call_log = repo.home_path().join("gh-calls.log");
    Scenario { repo, wt, call_log }
}

impl Scenario {
    /// Write the mock `gh`: PR 17 is open; the merge PUT answers `put`.
    pub(super) fn mock_gh(&self, put: MockResponse) {
        self.mock_gh_with(MockGh {
            put,
            ..MockGh::default()
        });
    }

    pub(super) fn mock_gh_with(&self, gh: MockGh) {
        // A dangling mock symlink makes PATH lookup fall through to the REAL gh.
        assert!(
            workspace_bin("mock-stub").exists(),
            "mock-stub is not built; run `cargo build -p mock-stub` (a missing stub would \
fall through to the real gh)"
        );
        MockConfig::new("gh")
            .version("gh version 2.0.0 (mock)")
            .command("auth", gh.auth)
            .command(
                "pr list",
                MockResponse::output(&gh.pr.map_or("\n".to_string(), |pr| format!("{pr}\n"))),
            )
            .command("pr close", MockResponse::exit(0))
            .command(
                "pr create",
                MockResponse::output("https://github.com/o/r/pull/18\n"),
            )
            .command("api -X POST", gh.post)
            .command("api -X PUT", gh.put)
            .command("api -X DELETE", gh.delete)
            .command("_default", MockResponse::exit(1))
            .write(self.repo.mock_bin_path().expect("mock bin dir"));
        if gh.publish_squash {
            self.install_squash_publisher();
        }
    }

    /// Wrap the mock `gh` so a successful merge PUT publishes the squash sha it
    /// printed to origin's `main`, the way GitHub's merge does.
    ///
    /// The mock itself runs unchanged (same config, same call log); only the
    /// `gh api -X PUT` case gets the extra step. The squash commit is pushed from
    /// the scratch object store, so origin is the only place it lands.
    pub(super) fn install_squash_publisher(&self) {
        let bin = self.repo.mock_bin_path().expect("mock bin dir");
        let wrapper = bin.join("gh");
        let stub = std::fs::read_link(&wrapper).expect("mock gh is a symlink to mock-stub");
        // The stub reads its config by argv[0]'s file stem, so it keeps the name `gh`.
        let real_dir = bin.join("real-gh");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real = real_dir.join("gh");
        let _ = std::fs::remove_file(&real);
        std::os::unix::fs::symlink(stub, &real).unwrap();
        std::fs::remove_file(&wrapper).unwrap();
        let script = format!(
            r#"#!/bin/sh
case "$*" in
"api -X PUT "*) ;;
*) exec '{real}' "$@" ;;
esac
unset GIT_TRACE
out=$('{real}' "$@")
rc=$?
printf '%s' "$out"
if [ "$rc" -eq 0 ] && git --git-dir='{scratch}' cat-file -e "$out^{{commit}}" 2>/dev/null; then
  git --git-dir='{scratch}' push -q '{origin}' "$out:refs/heads/main" || {{
    echo "mock gh: publishing the squash commit to origin failed" >&2
    exit 97
  }}
fi
exit "$rc"
"#,
            real = real.display(),
            scratch = self.squash_scratch().display(),
            origin = self.repo.remote_path().expect("bare origin").display(),
        );
        std::fs::write(&wrapper, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A bare repo whose object store borrows the local repo's objects. Squash
    /// commits are created here so the local repo does not have them until wt
    /// fetches them from origin.
    pub(super) fn squash_scratch(&self) -> PathBuf {
        let scratch = self.repo.home_path().join("squash-scratch");
        if !scratch.exists() {
            self.repo
                .run_git(&["init", "-q", "--bare", scratch.to_str().unwrap()]);
            let objects = self.git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]);
            std::fs::write(
                scratch.join("objects/info/alternates"),
                format!("{objects}/objects\n"),
            )
            .unwrap();
        }
        scratch
    }

    pub(super) fn git(&self, args: &[&str]) -> String {
        self.repo.git_output(args)
    }

    pub(super) fn git_in_wt(&self, args: &[&str]) -> String {
        let mut full = vec!["-C", self.wt.to_str().unwrap()];
        full.extend_from_slice(args);
        self.repo.git_output(&full)
    }

    /// Create a commit with `tree` on top of `main`, standing in for the squash
    /// commit GitHub would create. It lives only in the scratch object store until
    /// the mock merge PUT publishes it to origin: publishing it earlier would look
    /// like a target that moved, and keeping it in the local repo would let
    /// verification pass without wt ever fetching it.
    pub(super) fn seed_squash_commit(&self, tree: &str) -> String {
        let main = self.git(&["rev-parse", "main"]);
        self.commit_squash(tree, &main)
    }

    pub(super) fn commit_squash(&self, tree: &str, parent: &str) -> String {
        let scratch = self.squash_scratch();
        self.git(&[
            "--git-dir",
            scratch.to_str().unwrap(),
            "commit-tree",
            tree,
            "-p",
            parent,
            "-m",
            "squash",
        ])
    }

    /// Origin's `main` tip.
    pub(super) fn origin_main(&self) -> String {
        self.git(&["ls-remote", "origin", "refs/heads/main"])
            .split_whitespace()
            .next()
            .expect("origin has main")
            .to_string()
    }

    /// `wt merge` keeping the worktree (`--no-remove`).
    pub(super) fn merge(&self) -> Output {
        self.run_merge(&["--no-remove"])
    }

    /// `wt merge` that removes the worktree after a successful merge.
    pub(super) fn merge_removing(&self) -> Output {
        self.run_merge(&[])
    }

    pub(super) fn run_merge(&self, extra: &[&str]) -> Output {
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
    pub(super) fn log_lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.call_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Every recorded `gh` call as its argv.
    pub(super) fn calls(&self) -> Vec<Vec<String>> {
        self.log_lines()
            .iter()
            .filter(|l| l.starts_with('['))
            .map(|l| serde_json::from_str(l).expect("call log line is a JSON array"))
            .collect()
    }

    pub(super) fn put_call(&self) -> Option<Vec<String>> {
        self.calls()
            .into_iter()
            .find(|c| c.contains(&"PUT".to_string()))
    }

    pub(super) fn has_delete(&self) -> bool {
        self.calls()
            .iter()
            .any(|c| c.contains(&"DELETE".to_string()))
    }
}

pub(super) fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub(super) fn sha_arg(call: &[String]) -> Option<&str> {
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
fn diverged_origin_stops_and_never_puts(repo: TestRepo) {
    let s = scenario(repo);
    recreate_with_unpushed_commits(&s);
    s.mock_gh(MockResponse::output("0".repeat(40).as_str()));
    let origin_main_before = s.git(&["rev-parse", "origin/main"]);
    let origin_feature_before = s.git(&["rev-parse", "origin/feature"]);

    let out = s.merge();

    assert!(!out.status.success(), "must stop; stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains(&origin_feature_before[..7]),
        "names origin's commit: {err}"
    );
    assert!(err.contains("commit A"), "names its subject: {err}");
    assert!(err.contains("git pull"), "remedy named: {err}");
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
fn equal_tree_diverged_origin_stops_with_no_special_case(repo: TestRepo) {
    let s = scenario(repo);
    // Remote: A then B. Local: one squashed commit with the same final tree.
    s.repo.commit_in_worktree(&s.wt, "b.txt", "b", "commit B");
    s.repo.run_git_in(&s.wt, &["push", "origin", "feature"]);
    let remote_head = s.git_in_wt(&["rev-parse", "origin/feature"]);
    s.repo.run_git_in(&s.wt, &["reset", "--soft", "main"]);
    s.repo.run_git_in(&s.wt, &["commit", "-m", "squashed A+B"]);
    assert_ne!(remote_head, s.git_in_wt(&["rev-parse", "HEAD"]));
    assert_eq!(
        s.git_in_wt(&["rev-parse", "HEAD^{tree}"]),
        s.git_in_wt(&["rev-parse", "origin/feature^{tree}"]),
        "the trees are equal"
    );
    s.mock_gh(MockResponse::output("0".repeat(40).as_str()));

    let out = s.merge();

    assert!(!out.status.success(), "stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("commit B"), "names origin's commit: {err}");
    assert!(err.contains("git pull"), "{err}");
    assert!(s.put_call().is_none(), "no PUT: {:?}", s.calls());
    assert!(!s.has_delete(), "no DELETE: {:?}", s.calls());
    assert_eq!(s.git(&["rev-parse", "origin/feature"]), remote_head);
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
    assert_eq!(
        s.origin_main(),
        squash,
        "the merge PUT published the squash to origin"
    );
    assert_eq!(
        s.git(&["rev-parse", "main"]),
        squash,
        "local main advanced to the fetched squash"
    );
}

#[rstest]
fn a_squash_that_never_reaches_origin_fails_verification(repo: TestRepo) {
    // Negative control for the verify tests: the mock reports a valid squash sha
    // but does not publish it. wt's fetch then has nothing to bring in, so
    // verification must fail rather than pass on a locally seeded object.
    let s = scenario(repo);
    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    let origin_main_before = s.origin_main();
    s.mock_gh_with(MockGh {
        put: MockResponse::output(&squash),
        publish_squash: false,
        ..MockGh::default()
    });

    let out = s.merge();

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("not present"), "{err}");
    assert!(err.contains("failed verification"), "{err}");
    assert!(s.put_call().is_some(), "the PUT was reached");
    assert!(!s.has_delete(), "no DELETE: {:?}", s.calls());
    assert_eq!(s.origin_main(), origin_main_before, "nothing published");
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
    assert_eq!(
        s.origin_main(),
        squash,
        "the squash reached origin, so the dropped content is what failed verification"
    );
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
        pr: Some(1409),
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

// ---- Publishing by default (BRW-5CK4QV) ----

/// A `github.com` origin URL that git rewrites to the local bare origin, so
/// the repo looks GitHub-hosted to wt while every push stays local.
const GITHUB_URL: &str = "https://github.com/o/r.git";

/// Like `scenario`, but `origin` is a github.com URL and `feature`
/// (commit A) is only pushed when `push_feature` is set.
fn github_scenario(mut repo: TestRepo, config: &str, push_feature: bool) -> Scenario {
    repo.setup_remote("main");
    repo.write_test_config(config);
    let wt = repo.add_worktree_with_commit("feature", "f.txt", "v1", "commit A");
    let bare = repo.remote_path().expect("bare origin").to_path_buf();
    repo.run_git(&["config", "remote.origin.url", GITHUB_URL]);
    repo.run_git(&[
        "config",
        &format!("url.{}.insteadOf", bare.display()),
        GITHUB_URL,
    ]);
    if push_feature {
        repo.run_git_in(&wt, &["push", "-u", "origin", "feature"]);
    }
    repo.setup_mock_gh();
    let call_log = repo.home_path().join("gh-calls.log");
    Scenario { repo, wt, call_log }
}

/// A user config with one pre-merge gate and no `push_to_origin`.
pub(super) fn gated_config(gate: &str) -> String {
    format!("[pre-merge]\ncheck = \"{gate}\"\n")
}

impl Scenario {
    /// `wt merge` with hooks enabled (the gates run).
    pub(super) fn merge_gated(&self, extra: &[&str]) -> Output {
        self.repo
            .wt_command()
            .args(["merge", "main", "--yes", "--no-remove"])
            .args(extra)
            .env("MOCK_CALL_LOG", &self.call_log)
            .current_dir(&self.wt)
            .output()
            .expect("wt merge")
    }

    /// The squash commit GitHub would make from `head` onto `parent`.
    pub(super) fn squash_onto(&self, parent: &str, head: &str) -> String {
        let merged = self.git(&["merge-tree", "--write-tree", parent, head]);
        let tree = merged.lines().next().expect("merge-tree tree").trim();
        self.commit_squash(tree, parent)
    }

    /// Argv of the first recorded `gh` call whose argv contains `word`.
    pub(super) fn call_with(&self, word: &str) -> Option<Vec<String>> {
        self.calls()
            .into_iter()
            .find(|c| c.iter().any(|a| a == word))
    }

    pub(super) fn position_of(&self, word: &str) -> Option<usize> {
        self.calls()
            .iter()
            .position(|c| c.iter().any(|a| a == word))
    }

    pub(super) fn origin_has(&self, branch: &str) -> bool {
        !self
            .git(&["ls-remote", "--heads", "origin", branch])
            .is_empty()
    }
}

/// Script that pushes commits to origin's `main` from a scratch clone, standing
/// in for someone else landing work while wt's gates run.
///
/// Args: origin, scratch dir, counter file, number of runs that move main.
/// Run `n` (1-based) of the gate pushes a new commit while `n <= moves`.
fn write_mover(repo: &TestRepo) -> PathBuf {
    let script = repo.home_path().join("mover.sh");
    std::fs::write(
        &script,
        r#"set -e
origin="$1"; scratch="$2"; counter="$3"; moves="$4"
n=$(cat "$counter" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$counter"
if [ "$n" -le "$moves" ]; then
  clone="$scratch/clone-$n"
  git clone -q "$origin" "$clone"
  git -C "$clone" config user.email t@example.com
  git -C "$clone" config user.name t
  echo "$n" > "$clone/moved-$n.txt"
  git -C "$clone" add .
  git -C "$clone" commit -q -m "main moved $n"
  git -C "$clone" push -q origin HEAD:main
fi
"#,
    )
    .unwrap();
    script
}

fn mover_gate(repo: &TestRepo, script: &Path, moves: u32) -> (String, PathBuf) {
    let origin = repo.remote_path().expect("bare origin");
    let scratch = repo.home_path().join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let counter = repo.home_path().join("gate-runs");
    let gate = format!(
        "sh '{}' '{}' '{}' '{}' {moves}",
        script.display(),
        origin.display(),
        scratch.display(),
        counter.display()
    );
    (gate, counter)
}

fn gate_runs(counter: &Path) -> u32 {
    std::fs::read_to_string(counter)
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or(0)
}

#[rstest]
fn human_github_origin_publishes_by_default(repo: TestRepo) {
    let s = github_scenario(repo, "", false);
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);
    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    s.mock_gh(MockResponse::output(&squash));

    let out = s.merge();

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("FirstPush"), "{}", stderr(&out));
    assert!(s.origin_has("feature"), "branch pushed");
    let put = s.put_call().expect("PUT recorded");
    assert_eq!(sha_arg(&put), Some(head.as_str()), "{put:?}");
}

/// Offline equivalent of `e2e_reconcile_runs_post_merge_hooks_and_cleanup`
/// (BRW-XZZCYC): the provider squash-merge is not a reason to return before the
/// project's post-merge hooks run.
#[rstest]
fn published_merge_runs_the_project_post_merge_hook(repo: TestRepo) {
    let mut repo = repo;
    repo.setup_remote("main");
    // Committed on main before the feature worktree exists, so origin's target
    // does not move under the base check and every worktree the hook could be
    // loaded from carries the hook.
    let sentinel = repo.home_path().join("post-merge-ran.txt");
    repo.write_project_config(&format!(
        "[post-merge]\nsentinel = \"echo 'merged {{{{ branch }}}} to {{{{ target }}}}' > '{}'\"\n",
        sentinel.display()
    ));
    repo.run_git(&["add", "-A"]);
    repo.run_git(&["commit", "-q", "-m", "post-merge hook"]);
    repo.run_git(&["push", "-q", "origin", "main"]);
    let s = github_scenario_on(repo, "");

    let head = s.git_in_wt(&["rev-parse", "HEAD"]);
    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    s.mock_gh(MockResponse::output(&squash));

    // `merge_gated` never passes `--no-hooks`, so the hooks run; `--yes` approves
    // the project command. `--no-remove` keeps the background worktree removal
    // away from the hook: cleanup is covered by
    // `success_without_no_remove_starts_worktree_removal`.
    let out = s.merge_gated(&[]);

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("FirstPush"), "{}", stderr(&out));
    let put = s.put_call().expect("PUT recorded");
    assert_eq!(sha_arg(&put), Some(head.as_str()), "{put:?}");
    assert_eq!(
        s.origin_main(),
        squash,
        "the merge PUT published the squash"
    );

    // post-merge runs in the background, after wt has exited.
    wait_for_file_content(&sentinel);
    let written = std::fs::read_to_string(&sentinel).unwrap();
    assert!(
        written.contains("merged feature to main"),
        "the hook saw the branch and target vars: {written}"
    );
}

#[rstest]
fn non_github_origin_merges_locally(repo: TestRepo) {
    let mut repo = repo;
    repo.setup_remote("main");
    repo.write_test_config("");
    let wt = repo.add_worktree_with_commit("feature", "f.txt", "v1", "commit A");
    repo.setup_mock_gh();
    let call_log = repo.home_path().join("gh-calls.log");
    let s = Scenario { repo, wt, call_log };
    s.mock_gh(MockResponse::exit(1));
    let main_before = s.git(&["rev-parse", "main"]);

    let out = s.run_merge(&["--no-remove", "--no-squash"]);

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(s.calls().is_empty(), "no gh call: {:?}", s.calls());
    assert_ne!(s.git(&["rev-parse", "main"]), main_before, "main advanced");
    assert!(!s.origin_has("feature"), "nothing pushed");
}

#[rstest]
fn explicit_false_opts_out_on_a_github_origin(repo: TestRepo) {
    let s = github_scenario(repo, "[merge]\npush_to_origin = false\n", false);
    s.mock_gh(MockResponse::exit(1));
    let main_before = s.git(&["rev-parse", "main"]);

    let out = s.run_merge(&["--no-remove", "--no-squash"]);

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(
        s.calls().is_empty(),
        "no gh call, not even auth: {:?}",
        s.calls()
    );
    assert_ne!(s.git(&["rev-parse", "main"]), main_before, "main advanced");
    assert!(!s.origin_has("feature"), "nothing pushed");
}

#[rstest]
fn unauthenticated_gh_fails_before_anything_is_pushed_or_committed(repo: TestRepo) {
    let s = github_scenario(repo, "", false);
    std::fs::write(s.wt.join("dirty.txt"), "uncommitted").unwrap();
    let head_before = s.git_in_wt(&["rev-parse", "HEAD"]);
    s.mock_gh_with(MockGh {
        auth: MockResponse::exit(1).with_stderr("You are not logged into any GitHub hosts"),
        ..MockGh::default()
    });

    let out = s.merge();

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("gh auth login"), "fix named: {err}");
    assert!(
        err.contains("push_to_origin = false"),
        "opt-out named: {err}"
    );
    assert!(err.contains("not authenticated"), "{err}");
    assert!(
        s.calls()
            .iter()
            .all(|c| c.first().map(String::as_str) == Some("auth")),
        "only the auth probe ran: {:?}",
        s.calls()
    );
    assert!(!s.origin_has("feature"), "nothing pushed");
    assert_eq!(
        s.git_in_wt(&["rev-parse", "HEAD"]),
        head_before,
        "no commit made"
    );
}

#[rstest]
fn status_is_posted_on_the_pushed_sha_before_the_put(repo: TestRepo) {
    let s = github_scenario(repo, &gated_config("true"), false);
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);
    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    s.mock_gh(MockResponse::output(&squash));

    let out = s.merge_gated(&[]);

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let post = s.call_with("POST").expect("status POST recorded");
    assert!(
        post.contains(&format!("repos/:owner/:repo/statuses/{head}")),
        "posted on the pushed head: {post:?}"
    );
    assert!(
        post.contains(&"context=wt/pre-merge".to_string()),
        "{post:?}"
    );
    assert!(post.contains(&"state=success".to_string()), "{post:?}");
    let description = post
        .iter()
        .find_map(|a| a.strip_prefix("description="))
        .expect("description");
    assert!(
        description.contains("1 gate"),
        "gate count listed: {description}"
    );
    assert!(description.chars().count() <= 140, "{description}");
    assert!(
        s.position_of("POST").unwrap() < s.position_of("PUT").unwrap(),
        "status precedes the merge: {:?}",
        s.calls()
    );
}

#[rstest]
fn status_post_failure_blocks_the_merge(repo: TestRepo) {
    let s = github_scenario(repo, &gated_config("true"), false);
    s.mock_gh_with(MockGh {
        post: MockResponse::exit(1).with_stderr("gh: Resource not accessible (HTTP 403)"),
        ..MockGh::default()
    });

    let out = s.merge_gated(&[]);

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("wt/pre-merge"), "{err}");
    assert!(err.contains("nothing was merged"), "{err}");
    assert!(s.put_call().is_none(), "no PUT: {:?}", s.calls());
}

#[rstest]
fn no_hooks_posts_no_status_and_warns(repo: TestRepo) {
    let s = github_scenario(repo, &gated_config("true"), false);
    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    s.mock_gh(MockResponse::output(&squash));

    let out = s.merge();

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(s.call_with("POST").is_none(), "no status: {:?}", s.calls());
    assert!(
        stderr(&out).contains("wt/pre-merge status will not be posted"),
        "{}",
        stderr(&out)
    );
}

#[rstest]
fn moved_base_is_rebased_onto_and_the_gates_run_again(repo: TestRepo) {
    let s = github_scenario(repo, "", false);
    // A commit on a scratch clone that the gate pushes to origin/main on its
    // first run, i.e. after wt has already gated a head without it.
    let scratch = s.repo.home_path().join("prepared");
    let origin = s.repo.remote_path().unwrap().to_path_buf();
    s.repo.run_git(&[
        "clone",
        "-q",
        origin.to_str().unwrap(),
        scratch.to_str().unwrap(),
    ]);
    s.repo
        .run_git_in(&scratch, &["config", "user.email", "t@example.com"]);
    s.repo.run_git_in(&scratch, &["config", "user.name", "t"]);
    s.repo
        .commit_in_worktree(&scratch, "moved.txt", "m", "main moved");
    let moved = s.git(&["-C", scratch.to_str().unwrap(), "rev-parse", "HEAD"]);
    s.repo
        .run_git(&["fetch", "-q", scratch.to_str().unwrap(), "HEAD"]);

    let counter = s.repo.home_path().join("gate-runs");
    let script = s.repo.home_path().join("push-prepared.sh");
    std::fs::write(
        &script,
        r#"set -e
n=$(cat "$2" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$2"
if [ "$n" -eq 1 ]; then git -C "$1" push -q origin HEAD:main; fi
"#,
    )
    .unwrap();
    s.repo.write_test_config(&gated_config(&format!(
        "sh '{}' '{}' '{}'",
        script.display(),
        scratch.display(),
        counter.display()
    )));
    let feature = s.git_in_wt(&["rev-parse", "HEAD"]);
    let squash = s.squash_onto(&moved, &feature);
    s.mock_gh(MockResponse::output(&squash));

    let out = s.merge_gated(&[]);

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(
        gate_runs(&counter),
        2,
        "gates re-ran once: {}",
        stderr(&out)
    );
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);
    assert_ne!(head, feature, "branch was rebased");
    let put = s.put_call().expect("PUT recorded");
    assert_eq!(
        sha_arg(&put),
        Some(head.as_str()),
        "merged the gated head: {put:?}"
    );
    assert_eq!(
        s.git_in_wt(&["merge-base", &moved, &head]),
        moved,
        "the moved target is in the merged head's history"
    );
    let post = s.call_with("POST").expect("status POST");
    assert!(
        post.contains(&format!("repos/:owner/:repo/statuses/{head}")),
        "status is on the rebased head: {post:?}"
    );
}

#[rstest]
fn base_that_keeps_moving_fails_after_three_gate_runs(repo: TestRepo) {
    let s = github_scenario(repo, "", false);
    let script = write_mover(&s.repo);
    let (gate, counter) = mover_gate(&s.repo, &script, 99);
    s.repo.write_test_config(&gated_config(&gate));
    s.mock_gh(MockResponse::exit(1));

    let out = s.merge_gated(&[]);

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("origin/main kept moving"), "{err}");
    assert_eq!(gate_runs(&counter), 3, "three gate runs, then stop: {err}");
    assert!(s.put_call().is_none(), "no PUT: {:?}", s.calls());
    assert!(s.call_with("POST").is_none(), "no status: {:?}", s.calls());
    assert!(!s.origin_has("feature"), "nothing was pushed");
}

#[rstest]
fn stale_base_is_rebased_before_the_first_gate_run(repo: TestRepo) {
    let s = github_scenario(repo, "", false);
    s.repo
        .commit_in_worktree(s.repo.root_path(), "m2.txt", "m2", "M2 on main");
    s.repo.run_git(&["push", "origin", "main"]);
    let moved = s.git(&["rev-parse", "origin/main"]);
    s.repo.run_git(&["reset", "--hard", "HEAD~1"]);
    let feature = s.git_in_wt(&["rev-parse", "HEAD"]);
    let squash = s.squash_onto(&moved, &feature);
    s.mock_gh(MockResponse::output(&squash));
    s.repo.write_test_config(&gated_config(&format!(
        "echo gate >> '{}'",
        s.repo.home_path().join("gate-runs").display()
    )));

    let out = s.merge_gated(&[]);

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let runs = std::fs::read_to_string(s.repo.home_path().join("gate-runs")).unwrap();
    assert_eq!(runs.lines().count(), 1, "one gate run on the rebased head");
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);
    assert_eq!(s.git_in_wt(&["merge-base", &moved, &head]), moved);
    let put = s.put_call().expect("PUT recorded");
    assert_eq!(sha_arg(&put), Some(head.as_str()), "{put:?}");
}

#[rstest]
fn no_rebase_refuses_a_moved_target_naming_origin(repo: TestRepo) {
    let s = github_scenario(repo, "", false);
    s.repo
        .commit_in_worktree(s.repo.root_path(), "m2.txt", "m2", "M2 on main");
    s.repo.run_git(&["push", "origin", "main"]);
    s.repo.run_git(&["reset", "--hard", "HEAD~1"]);
    s.mock_gh(MockResponse::exit(1));

    let out = s.merge_gated(&["--no-rebase"]);

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("origin/main"), "{}", stderr(&out));
    assert!(stderr(&out).contains("not rebased"), "{}", stderr(&out));
    assert!(s.put_call().is_none(), "no PUT: {:?}", s.calls());
    assert!(!s.origin_has("feature"), "nothing was pushed");
}

#[rstest]
fn ruleset_refusal_names_the_cause_and_remedy(repo: TestRepo) {
    let s = github_scenario(repo, "", false);
    s.mock_gh(MockResponse::exit(1).with_stderr(
        "gh: Repository rule violations found\n\nRequired status check \"build\" is expected.\n\
 (HTTP 405)",
    ));

    let out = s.merge();

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("\"build\""), "names the check: {err}");
    assert!(err.contains("wt/pre-merge"), "names the remedy: {err}");
    assert!(err.contains("[[pre-merge]]"), "{err}");
    assert!(s.put_call().is_some(), "PUT reached");
    assert!(!s.has_delete(), "no DELETE after a refused merge");
}

// ---- Round 2: gated trees, merge-in for pushed branches, base fetch, ruleset text ----

impl Scenario {
    /// A scratch clone of origin with one new commit on top of `branch`, and the
    /// commit's objects fetched into the local repo (into FETCH_HEAD only, so no
    /// tracking ref moves). Returns the clone and the commit sha.
    pub(super) fn prepared_commit(
        &self,
        name: &str,
        branch: &str,
        file: &str,
    ) -> (PathBuf, String) {
        let clone = self.repo.home_path().join(format!("prepared-{name}"));
        let origin = self.repo.remote_path().expect("bare origin");
        self.repo.run_git(&[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            clone.to_str().unwrap(),
        ]);
        self.repo
            .run_git_in(&clone, &["config", "user.email", "t@example.com"]);
        self.repo.run_git_in(&clone, &["config", "user.name", "t"]);
        if branch != "main" {
            self.repo.run_git_in(
                &clone,
                &["checkout", "-q", "-b", branch, &format!("origin/{branch}")],
            );
        }
        self.repo
            .commit_in_worktree(&clone, file, &format!("{file} from {name}"), name);
        let sha = self.git(&["-C", clone.to_str().unwrap(), "rev-parse", "HEAD"]);
        self.repo
            .run_git(&["fetch", "-q", clone.to_str().unwrap(), "HEAD"]);
        (clone, sha)
    }

    /// A gate that, on its first run only, pushes the clone's HEAD to origin's
    /// `branch`: another session landing work while wt's gates run. Returns the
    /// gate command and the file counting its runs.
    pub(super) fn pusher_gate(&self, clone: &Path, branch: &str) -> (String, PathBuf) {
        let counter = self.repo.home_path().join("gate-runs");
        let script = self.repo.home_path().join("push-once.sh");
        std::fs::write(
            &script,
            r#"set -e
n=$(cat "$2" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$2"
if [ "$n" -eq 1 ]; then git -C "$1" push -q origin "HEAD:refs/heads/$3"; fi
"#,
        )
        .unwrap();
        let gate = format!(
            "sh '{}' '{}' '{}' '{branch}'",
            script.display(),
            clone.display(),
            counter.display()
        );
        (gate, counter)
    }

    /// Every recorded `gh` call that posts a commit status.
    pub(super) fn status_posts(&self) -> Vec<Vec<String>> {
        self.calls()
            .into_iter()
            .filter(|c| c.contains(&"POST".to_string()))
            .collect()
    }

    /// A `wt merge` that stopped because origin's `feature` holds `foreign`, a
    /// commit local HEAD lacks: the error names it and says to pull, and nothing
    /// was posted, merged, deleted or restacked.
    pub(super) fn assert_stopped_on_foreign(&self, out: &Output, foreign: &str, subject: &str) {
        let err = stderr(out);
        assert!(!out.status.success(), "must stop; stderr: {err}");
        assert!(err.contains(&foreign[..7]), "names the short sha: {err}");
        assert!(err.contains(subject), "names the subject: {err}");
        assert!(err.contains("git pull"), "tells the user to pull: {err}");
        assert!(
            err.contains("Nothing was pushed, posted or merged"),
            "{err}"
        );
        assert!(
            self.status_posts().is_empty(),
            "no status POST: {:?}",
            self.calls()
        );
        assert!(
            self.put_call().is_none(),
            "no merge PUT: {:?}",
            self.calls()
        );
        assert!(!self.has_delete(), "no DELETE: {:?}", self.calls());
    }

    pub(super) fn origin_branch(&self, branch: &str) -> String {
        self.git(&["ls-remote", "origin", &format!("refs/heads/{branch}")])
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string()
    }
}

fn posted_on(post: &[String], sha: &str) -> bool {
    post.contains(&format!("repos/:owner/:repo/statuses/{sha}"))
}

#[rstest]
fn a_commit_pushed_to_origin_during_gating_stops_before_any_status_or_merge(repo: TestRepo) {
    let s = github_scenario(repo, "", true);
    let before = s.git_in_wt(&["rev-parse", "HEAD"]);
    // Another session pushes commit X to origin/feature while the first gate runs.
    let (clone, extra) = s.prepared_commit("extra", "feature", "x.txt");
    let (gate, counter) = s.pusher_gate(&clone, "feature");
    s.repo.write_test_config(&gated_config(&gate));
    s.mock_gh(MockResponse::output(&"0".repeat(40)));

    let out = s.merge_gated(&[]);

    // The gate ran once and pushed X, so reconciliation (not the pre-gate check)
    // is what saw it.
    s.assert_stopped_on_foreign(&out, &extra, "extra");
    assert_eq!(gate_runs(&counter), 1, "{}", stderr(&out));
    assert_eq!(
        s.git_in_wt(&["rev-parse", "HEAD"]),
        before,
        "X not folded in"
    );
    assert_eq!(
        s.origin_branch("feature"),
        extra,
        "origin keeps X untouched"
    );
}

#[rstest]
fn a_commit_pushed_to_origin_before_the_merge_stops_before_the_gates_run(repo: TestRepo) {
    let s = github_scenario(repo, "", true);
    let before = s.git_in_wt(&["rev-parse", "HEAD"]);
    let (clone, extra) = s.prepared_commit("extra", "feature", "x.txt");
    s.repo
        .run_git_in(&clone, &["push", "-q", "origin", "HEAD:refs/heads/feature"]);
    let (gate, counter) = mover_gate(&s.repo, &write_mover(&s.repo), 0);
    s.repo.write_test_config(&gated_config(&gate));
    s.mock_gh(MockResponse::output(&"0".repeat(40)));

    let out = s.merge_gated(&[]);

    s.assert_stopped_on_foreign(&out, &extra, "extra");
    assert_eq!(gate_runs(&counter), 0, "no gate ran: {}", stderr(&out));
    assert_eq!(
        s.git_in_wt(&["rev-parse", "HEAD"]),
        before,
        "X not folded in"
    );
    assert_eq!(s.origin_branch("feature"), extra);
}

#[rstest]
fn diverged_origin_stops_before_the_gates_run_and_never_discards_the_commit(repo: TestRepo) {
    let s = github_scenario(repo, "", true);
    s.repo
        .commit_in_worktree(&s.wt, "y.txt", "y", "local only Y");
    let local = s.git_in_wt(&["rev-parse", "HEAD"]);
    let (clone, extra) = s.prepared_commit("extra", "feature", "x.txt");
    s.repo
        .run_git_in(&clone, &["push", "-q", "origin", "HEAD:refs/heads/feature"]);
    let (gate, counter) = mover_gate(&s.repo, &write_mover(&s.repo), 0);
    s.repo.write_test_config(&gated_config(&gate));
    s.mock_gh(MockResponse::output(&"0".repeat(40)));

    let out = s.merge_gated(&[]);

    s.assert_stopped_on_foreign(&out, &extra, "extra");
    assert_eq!(gate_runs(&counter), 0, "no gate ran: {}", stderr(&out));
    assert_eq!(
        s.git_in_wt(&["rev-parse", "HEAD"]),
        local,
        "local untouched"
    );
    assert_eq!(s.origin_branch("feature"), extra, "X still on origin");
    assert!(!s.origin_has("feature-v2"), "no restack branch was made");
}

#[rstest]
fn an_equal_tree_empty_commit_on_origin_stops_like_any_other(repo: TestRepo) {
    let s = github_scenario(repo, "", true);
    let before = s.git_in_wt(&["rev-parse", "HEAD"]);
    let clone = s.repo.home_path().join("prepared-empty");
    let origin = s.repo.remote_path().expect("bare origin").to_path_buf();
    s.repo.run_git(&[
        "clone",
        "-q",
        origin.to_str().unwrap(),
        clone.to_str().unwrap(),
    ]);
    s.repo
        .run_git_in(&clone, &["config", "user.email", "t@example.com"]);
    s.repo.run_git_in(&clone, &["config", "user.name", "t"]);
    s.repo.run_git_in(
        &clone,
        &["checkout", "-q", "-b", "feature", "origin/feature"],
    );
    s.repo
        .run_git_in(&clone, &["commit", "-q", "--allow-empty", "-m", "empty X"]);
    s.repo
        .run_git_in(&clone, &["push", "-q", "origin", "HEAD:refs/heads/feature"]);
    let extra = s.git(&["-C", clone.to_str().unwrap(), "rev-parse", "HEAD"]);
    assert_eq!(
        s.git(&["-C", clone.to_str().unwrap(), "rev-parse", "HEAD^{tree}"]),
        s.git_in_wt(&["rev-parse", "HEAD^{tree}"]),
        "X has the gated tree"
    );
    let (gate, counter) = mover_gate(&s.repo, &write_mover(&s.repo), 0);
    s.repo.write_test_config(&gated_config(&gate));
    s.mock_gh(MockResponse::output(&"0".repeat(40)));

    let out = s.merge_gated(&[]);

    s.assert_stopped_on_foreign(&out, &extra, "empty X");
    assert_eq!(gate_runs(&counter), 0, "no gate ran: {}", stderr(&out));
    assert_eq!(s.git_in_wt(&["rev-parse", "HEAD"]), before);
}

#[rstest]
fn a_diverging_push_during_gating_stops_and_never_restacks_over_it(repo: TestRepo) {
    let s = github_scenario(repo, "", true);
    s.repo
        .commit_in_worktree(&s.wt, "b.txt", "b", "commit B unpushed");
    let local = s.git_in_wt(&["rev-parse", "HEAD"]);
    // Another session pushes X to origin/feature during the gate: origin and
    // local diverge.
    let (clone, extra) = s.prepared_commit("extra", "feature", "x.txt");
    let (gate, counter) = s.pusher_gate(&clone, "feature");
    s.repo.write_test_config(&gated_config(&gate));
    s.mock_gh(MockResponse::output(&"0".repeat(40)));

    let out = s.merge_gated(&[]);

    s.assert_stopped_on_foreign(&out, &extra, "extra");
    assert_eq!(gate_runs(&counter), 1, "{}", stderr(&out));
    assert_eq!(
        s.git_in_wt(&["rev-parse", "HEAD"]),
        local,
        "local untouched"
    );
    assert_eq!(s.origin_branch("feature"), extra, "X still on origin");
    assert!(!s.origin_has("feature-v2"), "no restack branch was made");
}

#[rstest]
fn a_commit_pushed_during_gating_stops_before_the_moved_target_is_merged_in(repo: TestRepo) {
    let s = github_scenario(repo, "", true);
    let before = s.git_in_wt(&["rev-parse", "HEAD"]);
    // During the first gate run main moves AND another session pushes X to
    // origin/feature: merging main in would fold X into a head no gate saw.
    let (main_clone, _moved) = s.prepared_commit("moved", "main", "moved.txt");
    let (feature_clone, extra) = s.prepared_commit("extra", "feature", "x.txt");
    let counter = s.repo.home_path().join("gate-runs");
    let script = s.repo.home_path().join("push-both.sh");
    std::fs::write(
        &script,
        r#"set -e
n=$(cat "$3" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$3"
if [ "$n" -eq 1 ]; then
  git -C "$1" push -q origin HEAD:refs/heads/main
  git -C "$2" push -q origin HEAD:refs/heads/feature
fi
"#,
    )
    .unwrap();
    let gate = format!(
        "sh '{}' '{}' '{}' '{}'",
        script.display(),
        main_clone.display(),
        feature_clone.display(),
        counter.display()
    );
    s.repo.write_test_config(&gated_config(&gate));
    s.mock_gh(MockResponse::output(&"0".repeat(40)));

    let out = s.merge_gated(&[]);

    s.assert_stopped_on_foreign(&out, &extra, "extra");
    assert_eq!(gate_runs(&counter), 1, "{}", stderr(&out));
    assert_eq!(
        s.git_in_wt(&["rev-parse", "HEAD"]),
        before,
        "the moved target was not merged into the branch"
    );
}

#[rstest]
fn pushed_branch_gets_the_moved_target_merged_in_and_fast_forward_pushed(repo: TestRepo) {
    let s = github_scenario(repo, "", true);
    let before = s.git_in_wt(&["rev-parse", "HEAD"]);
    // main moves on origin while the first gate runs, after wt gated `before`.
    let (clone, moved) = s.prepared_commit("moved", "main", "moved.txt");
    let (gate, counter) = s.pusher_gate(&clone, "main");
    s.repo.write_test_config(&gated_config(&gate));
    let squash = s.squash_onto(&moved, &before);
    s.mock_gh(MockResponse::output(&squash));

    let out = s.merge_gated(&[]);

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(gate_runs(&counter), 2, "gates re-ran: {}", stderr(&out));
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);
    let parents = s.git_in_wt(&["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().skip(1).collect::<Vec<_>>(),
        [before.as_str(), moved.as_str()],
        "a merge commit of the old head and the moved target, not a rewrite"
    );
    assert_eq!(s.origin_branch("feature"), head, "origin/feature updated");
    assert!(
        stderr(&out).contains("FastForwardPushed"),
        "pushed without force: {}",
        stderr(&out)
    );
    let put = s.put_call().expect("PUT recorded");
    assert_eq!(sha_arg(&put), Some(head.as_str()), "{put:?}");
    assert!(
        put.contains(&"commit_title=commit A".to_string()),
        "the merge commit does not replace the branch's own subject: {put:?}"
    );
    assert!(posted_on(&s.status_posts()[0], &head), "{:?}", s.calls());
}

#[rstest]
fn merging_the_moved_target_into_a_pushed_branch_stops_cleanly_on_a_conflict(repo: TestRepo) {
    let s = github_scenario(repo, "", true);
    let before = s.git_in_wt(&["rev-parse", "HEAD"]);
    // main gains its own f.txt: an add/add conflict with the feature's f.txt.
    let (clone, _moved) = s.prepared_commit("moved", "main", "f.txt");
    s.repo
        .run_git_in(&clone, &["push", "-q", "origin", "HEAD:main"]);
    s.mock_gh(MockResponse::exit(1));

    let out = s.merge_gated(&[]);

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("conflicts in f.txt"), "{err}");
    assert!(err.contains("merge was aborted"), "{err}");
    assert!(
        err.contains("git merge origin/main"),
        "how to resolve: {err}"
    );
    assert_eq!(
        s.git_in_wt(&["status", "--porcelain"]),
        "",
        "worktree left clean, no merge in progress"
    );
    assert_eq!(s.git_in_wt(&["rev-parse", "HEAD"]), before);
    assert_eq!(s.origin_branch("feature"), before, "nothing pushed");
    assert!(s.put_call().is_none(), "no PUT: {:?}", s.calls());
}

#[rstest]
fn no_rebase_refuses_merging_the_moved_target_into_a_pushed_branch(repo: TestRepo) {
    let s = github_scenario(repo, "", true);
    let before = s.git_in_wt(&["rev-parse", "HEAD"]);
    let (clone, _moved) = s.prepared_commit("moved", "main", "moved.txt");
    s.repo
        .run_git_in(&clone, &["push", "-q", "origin", "HEAD:main"]);
    s.mock_gh(MockResponse::exit(1));

    let out = s.merge_gated(&["--no-rebase"]);

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("origin/main"), "{}", stderr(&out));
    assert!(stderr(&out).contains("not rebased"), "{}", stderr(&out));
    assert_eq!(
        s.git_in_wt(&["rev-parse", "HEAD"]),
        before,
        "branch untouched"
    );
    assert!(s.put_call().is_none(), "no PUT: {:?}", s.calls());
}

#[rstest]
fn base_check_sees_a_moved_target_when_the_fetch_refspec_omits_it(repo: TestRepo) {
    let s = github_scenario(repo, "", false);
    // `git fetch origin main` leaves origin/main stale unless the fetch refspec
    // maps it; wt must still see the move.
    s.repo.run_git(&[
        "config",
        "remote.origin.fetch",
        "+refs/heads/feature:refs/remotes/origin/feature",
    ]);
    let stale = s.git(&["rev-parse", "origin/main"]);
    let (clone, moved) = s.prepared_commit("moved", "main", "moved.txt");
    s.repo
        .run_git_in(&clone, &["push", "-q", "origin", "HEAD:main"]);
    assert_eq!(
        s.git(&["rev-parse", "origin/main"]),
        stale,
        "setup: the local tracking ref is stale"
    );
    let feature = s.git_in_wt(&["rev-parse", "HEAD"]);
    let squash = s.squash_onto(&moved, &feature);
    s.mock_gh(MockResponse::output(&squash));
    s.repo.write_test_config(&gated_config(&format!(
        "echo gate >> '{}'",
        s.repo.home_path().join("gate-runs").display()
    )));

    let out = s.merge_gated(&[]);

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);
    assert_ne!(head, feature, "the stale base was noticed and rebased onto");
    assert_eq!(s.git_in_wt(&["merge-base", &moved, &head]), moved);
    let put = s.put_call().expect("PUT recorded");
    assert_eq!(sha_arg(&put), Some(head.as_str()), "{put:?}");
}

const WT_STATUS_REQUIRED: &str = "gh: Repository rule violations found\n\nRequired status check \
\"wt/pre-merge\" is expected.\n (HTTP 405)";

#[rstest]
fn ruleset_rejecting_the_posted_status_says_so(repo: TestRepo) {
    let s = github_scenario(repo, &gated_config("true"), false);
    s.mock_gh(MockResponse::exit(1).with_stderr(WT_STATUS_REQUIRED));

    let out = s.merge_gated(&[]);

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(s.call_with("POST").is_some(), "wt did post the status");
    assert!(err.contains("rejected the one wt posted"), "{err}");
    assert!(err.contains("Any source"), "ruleset fix named: {err}");
    assert!(!err.contains("gates were skipped"), "{err}");
}

#[rstest]
fn ruleset_requiring_the_status_after_skipped_gates_says_they_were_skipped(repo: TestRepo) {
    let s = github_scenario(repo, &gated_config("true"), false);
    s.mock_gh(MockResponse::exit(1).with_stderr(WT_STATUS_REQUIRED));

    let out = s.merge();

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(s.call_with("POST").is_none(), "no status was posted");
    assert!(err.contains("gates were skipped"), "{err}");
    assert!(!err.contains("rejected the one wt posted"), "{err}");
}

/// brw-op70c6: local `main` is stale (it lacks an earlier PR that origin has) and
/// the branch's single commit sits on top of that earlier PR. The PR title/body
/// and the squash-merge message must be the branch's own commit, not a summary
/// of the earlier PR measured against the stale local target.
#[rstest]
fn single_commit_on_a_stale_local_target_keeps_its_own_message(repo: TestRepo) {
    let s = github_scenario(repo, "", false);
    s.repo.commit_in_worktree(
        s.repo.root_path(),
        "m2.txt",
        "m2",
        "feat(merge): earlier PR",
    );
    s.repo.run_git(&["push", "origin", "main"]);
    let moved = s.git(&["rev-parse", "origin/main"]);
    s.repo.run_git_in(
        &s.wt,
        &[
            "commit",
            "--amend",
            "-m",
            "chore(fleet-config): own subject",
            "-m",
            "own body line",
        ],
    );
    s.repo.run_git_in(&s.wt, &["rebase", "main"]);
    s.repo.run_git(&["reset", "--hard", "HEAD~1"]);
    let feature = s.git_in_wt(&["rev-parse", "HEAD"]);
    let squash = s.squash_onto(&moved, &feature);
    s.mock_gh_with(MockGh {
        pr: None,
        put: MockResponse::output(&squash),
        ..MockGh::default()
    });

    let out = s.merge_gated(&[]);

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let subject = "chore(fleet-config): own subject";
    let create = s.call_with("create").expect("pr create ran");
    assert!(create.contains(&subject.to_string()), "{create:?}");
    assert!(create.contains(&"own body line".to_string()), "{create:?}");
    let put = s.put_call().expect("PUT recorded");
    assert!(put.contains(&format!("commit_title={subject}")), "{put:?}");
    assert!(
        put.contains(&"commit_message=own body line".to_string()),
        "{put:?}"
    );
    for arg in create.iter().chain(put.iter()) {
        assert!(!arg.contains("earlier PR"), "{arg}");
        assert!(!arg.contains("Squash commits from"), "{arg}");
    }
}

/// brw-op70c6 F1: a single commit whose subject paragraph is wrapped over two
/// lines. The PR title and the squash commit title are git's `%s` (the folded
/// subject), and the body is exactly `%b`, not the wrapped continuation.
#[rstest]
fn single_commit_with_a_wrapped_subject_paragraph_uses_git_subject_and_body(repo: TestRepo) {
    let s = github_scenario(repo, "", false);
    s.repo.run_git_in(
        &s.wt,
        &[
            "commit",
            "--amend",
            "-m",
            "fix foo\nbar continuation\n\nthe body line",
        ],
    );
    let subject = s.git_in_wt(&["log", "-1", "--format=%s"]);
    let body = s.git_in_wt(&["log", "-1", "--format=%b"]);
    assert_eq!(subject, "fix foo bar continuation");
    assert_eq!(body, "the body line");
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);
    let tree = s.git_in_wt(&["rev-parse", "HEAD^{tree}"]);
    let squash = s.seed_squash_commit(&tree);
    s.mock_gh_with(MockGh {
        pr: None,
        put: MockResponse::output(&squash),
        ..MockGh::default()
    });

    let out = s.merge_gated(&[]);

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let create = s.call_with("create").expect("pr create ran");
    let title_at = create
        .iter()
        .position(|a| a == "--title")
        .expect("--title passed");
    assert_eq!(create[title_at + 1], subject, "{create:?}");
    let body_at = create
        .iter()
        .position(|a| a == "--body")
        .expect("--body passed");
    assert_eq!(create[body_at + 1], body, "{create:?}");
    let put = s.put_call().expect("PUT recorded");
    assert_eq!(sha_arg(&put), Some(head.as_str()), "{put:?}");
    assert!(put.contains(&format!("commit_title={subject}")), "{put:?}");
    assert!(put.contains(&format!("commit_message={body}")), "{put:?}");
}

// ---- Selective re-gating (BRW-0UJM6D) ----

/// A change a prepared target commit makes.
pub(super) enum Change {
    Write(&'static str, &'static str),
    Rename(&'static str, &'static str),
}

/// Shell command that appends a line to gate `name`'s run counter.
fn count_gate(home: &Path, name: &str) -> String {
    format!(
        "echo x >> '{}'",
        home.join(format!("runs-{name}")).display()
    )
}

/// How many times gate `name` ran.
fn gate_count(home: &Path, name: &str) -> usize {
    std::fs::read_to_string(home.join(format!("runs-{name}")))
        .map(|runs| runs.lines().count())
        .unwrap_or(0)
}

/// A gate that pushes the `n`-th line of `moves.txt` (a sha) to origin's `main`
/// on its `n`-th run, standing in for someone landing work while the gates run.
fn mover_gate_command(home: &Path, scratch: &Path) -> String {
    let script = home.join("mover.sh");
    std::fs::write(
        &script,
        r#"set -e
scratch="$1"; counter="$2"; moves="$3"; runs="$4"
n=$(cat "$counter" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$counter"
echo x >> "$runs"
sha=$(sed -n "${n}p" "$moves" 2>/dev/null || true)
if [ -n "$sha" ]; then git -C "$scratch" push -q origin "$sha:refs/heads/main"; fi
"#,
    )
    .unwrap();
    format!(
        "sh '{}' '{}' '{}' '{}' '{}'",
        script.display(),
        scratch.display(),
        home.join("mover-count").display(),
        home.join("moves.txt").display(),
        home.join("runs-mover").display()
    )
}

/// `[[pre-merge]]` blocks for a mover plus the named gates, one gate per block.
fn project_config(home: &Path, gates: &[&str], paths: &str) -> String {
    let scratch = home.join("prepared");
    let mut toml = format!(
        "[[pre-merge]]\nmover = \"{}\"\n\n",
        mover_gate_command(home, &scratch)
    );
    for gate in gates {
        toml.push_str(&format!(
            "[[pre-merge]]\n{gate} = \"{}\"\n\n",
            count_gate(home, gate)
        ));
    }
    toml.push_str(paths);
    toml
}

/// `github_scenario` whose main already holds `project_toml` as
/// `.config/wt.toml`, `other/x.txt` and `worker/y.txt`, pushed to origin.
fn regate_scenario(mut repo: TestRepo, user_config: &str, project_toml: &str) -> Scenario {
    repo.setup_remote("main");
    repo.write_project_config(project_toml);
    std::fs::create_dir_all(repo.root_path().join("other")).unwrap();
    std::fs::create_dir_all(repo.root_path().join("worker")).unwrap();
    std::fs::write(repo.root_path().join("other/x.txt"), "x").unwrap();
    std::fs::write(repo.root_path().join("worker/y.txt"), "y").unwrap();
    repo.run_git(&["add", "-A"]);
    repo.run_git(&["commit", "-q", "-m", "gates and sources"]);
    repo.run_git(&["push", "-q", "origin", "main"]);
    github_scenario_on(repo, user_config)
}

/// The tail of `github_scenario`, for a repo whose remote is already set up.
pub(super) fn github_scenario_on(mut repo: TestRepo, config: &str) -> Scenario {
    repo.write_test_config(config);
    let wt = repo.add_worktree_with_commit("feature", "f.txt", "v1", "commit A");
    let bare = repo.remote_path().expect("bare origin").to_path_buf();
    repo.run_git(&["config", "remote.origin.url", GITHUB_URL]);
    repo.run_git(&[
        "config",
        &format!("url.{}.insteadOf", bare.display()),
        GITHUB_URL,
    ]);
    repo.setup_mock_gh();
    let call_log = repo.home_path().join("gh-calls.log");
    Scenario { repo, wt, call_log }
}

impl Scenario {
    /// Prepare one target commit per entry of `moves` on a scratch clone (each on
    /// top of the previous), make them reachable locally, and tell the mover gate
    /// to push the `n`-th one on its `n`-th run. Returns the last commit.
    pub(super) fn prepare_moves(&self, moves: &[&[Change]]) -> String {
        let scratch = self.repo.home_path().join("prepared");
        let origin = self.repo.remote_path().unwrap().to_path_buf();
        self.repo.run_git(&[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            scratch.to_str().unwrap(),
        ]);
        self.repo
            .run_git_in(&scratch, &["config", "user.email", "t@example.com"]);
        self.repo
            .run_git_in(&scratch, &["config", "user.name", "t"]);
        let mut shas = Vec::new();
        for (index, changes) in moves.iter().enumerate() {
            for change in *changes {
                match change {
                    Change::Write(path, content) => {
                        let file = scratch.join(path);
                        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                        let existing = std::fs::read_to_string(&file).unwrap_or_default();
                        std::fs::write(&file, format!("{existing}{content}")).unwrap();
                    }
                    Change::Rename(from, to) => {
                        std::fs::create_dir_all(scratch.join(to).parent().unwrap()).unwrap();
                        self.repo.run_git_in(&scratch, &["mv", from, to]);
                    }
                }
            }
            self.repo.run_git_in(&scratch, &["add", "-A"]);
            self.repo.run_git_in(
                &scratch,
                &["commit", "-q", "-m", &format!("main moved {index}")],
            );
            shas.push(self.git(&["-C", scratch.to_str().unwrap(), "rev-parse", "HEAD"]));
        }
        self.repo
            .run_git(&["fetch", "-q", scratch.to_str().unwrap(), "HEAD"]);
        std::fs::write(
            self.repo.home_path().join("moves.txt"),
            shas.iter()
                .map(|sha| format!("{sha}\n"))
                .collect::<String>(),
        )
        .unwrap();
        shas.pop().expect("at least one move")
    }

    /// Mock the merge PUT with the squash of the feature onto `moved`.
    pub(super) fn mock_squash_onto(&self, moved: &str) {
        let feature = self.git_in_wt(&["rev-parse", "HEAD"]);
        let squash = self.squash_onto(moved, &feature);
        self.mock_gh(MockResponse::output(&squash));
    }

    /// Commit `project_toml` as the feature branch's `.config/wt.toml`.
    pub(super) fn commit_branch_config(&self, project_toml: &str) {
        std::fs::write(self.wt.join(".config/wt.toml"), project_toml).unwrap();
        self.git_in_wt(&["add", ".config/wt.toml"]);
        self.git_in_wt(&["commit", "-q", "-m", "edit project config"]);
    }

    pub(super) fn runs(&self, gate: &str) -> usize {
        gate_count(self.repo.home_path(), gate)
    }

    /// The merge landed the gated head: PUT and status are on the final HEAD.
    pub(super) fn assert_landed(&self, out: &Output) {
        assert!(out.status.success(), "stderr: {}", stderr(out));
        let head = self.git_in_wt(&["rev-parse", "HEAD"]);
        let put = self.put_call().expect("PUT recorded");
        assert_eq!(sha_arg(&put), Some(head.as_str()), "{put:?}");
        let post = self.call_with("POST").expect("status POST");
        assert!(
            post.contains(&format!("repos/:owner/:repo/statuses/{head}")),
            "status is on the final head: {post:?}"
        );
    }

    /// The merge stopped before any gate ran and pushed nothing.
    pub(super) fn assert_stopped_before_gates(&self, out: &Output, fragments: &[&str]) {
        assert!(!out.status.success(), "must fail; stderr: {}", stderr(out));
        let err = stderr(out);
        for fragment in fragments {
            assert!(err.contains(fragment), "missing {fragment:?}: {err}");
        }
        for gate in ["mover", "worker", "lint"] {
            assert_eq!(self.runs(gate), 0, "{gate} ran: {err}");
        }
        assert!(!self.origin_has("feature"), "nothing was pushed");
        assert!(self.call_with("POST").is_none(), "no status posted");
    }
}

const WORKER_PATHS: &str = "[pre-merge-paths]\nworker = [\"worker/**\"]\n";

#[rstest]
fn docs_only_advance_skips_the_declared_gate_and_lands(repo: TestRepo) {
    let toml = project_config(repo.home_path(), &["lint", "worker"], WORKER_PATHS);
    let s = regate_scenario(repo, "", &toml);
    let moved = s.prepare_moves(&[&[Change::Write("docs/readme.md", "docs")]]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    s.assert_landed(&out);
    assert_eq!(s.runs("mover"), 2, "the gates ran twice: {}", stderr(&out));
    assert_eq!(s.runs("worker"), 1, "worker was skipped on the re-run");
    assert_eq!(s.runs("lint"), 2, "an undeclared gate re-runs");
    assert!(
        stderr(&out).contains("skipping worker"),
        "names the skipped gate: {}",
        stderr(&out)
    );
    let post = s.call_with("POST").expect("status POST");
    assert!(
        post.iter().any(|arg| arg.contains("1 carried")),
        "the status says a gate was carried: {post:?}"
    );
}

#[rstest]
fn declared_path_advance_reruns_the_gate(repo: TestRepo) {
    let toml = project_config(repo.home_path(), &["worker"], WORKER_PATHS);
    let s = regate_scenario(repo, "", &toml);
    let moved = s.prepare_moves(&[&[Change::Write("worker/a.txt", "a")]]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    s.assert_landed(&out);
    assert_eq!(s.runs("worker"), 2, "{}", stderr(&out));
}

#[rstest]
fn unnamed_gate_always_reruns(repo: TestRepo) {
    let home = repo.home_path().to_path_buf();
    let toml = format!(
        "pre-merge = [\n  \"{}\",\n  \"{}\",\n  {{ worker = \"{}\" }},\n]\n\n{WORKER_PATHS}",
        mover_gate_command(&home, &home.join("prepared")),
        count_gate(&home, "unnamed"),
        count_gate(&home, "worker"),
    );
    let s = regate_scenario(repo, "", &toml);
    let moved = s.prepare_moves(&[&[Change::Write("docs/readme.md", "docs")]]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    s.assert_landed(&out);
    assert_eq!(s.runs("unnamed"), 2, "{}", stderr(&out));
    assert_eq!(s.runs("worker"), 1, "{}", stderr(&out));
}

/// A gate that commits `worker/fmt.txt` to the feature branch on its first run,
/// as a formatter that commits its fixes would.
fn committing_gate(home: &Path) -> String {
    let script = home.join("fmt.sh");
    std::fs::write(
        &script,
        r#"set -e
marker="$1"
if [ ! -f "$marker" ]; then
  mkdir -p worker
  echo fmt > worker/fmt.txt
  git add worker/fmt.txt
  git -c user.email=t@example.com -c user.name=t commit -q -m "fmt"
  echo x > "$marker"
fi
"#,
    )
    .unwrap();
    format!(
        "sh '{}' '{}'",
        script.display(),
        home.join("fmt-done").display()
    )
}

#[rstest]
fn a_commit_made_by_a_gate_counts_as_a_change_for_the_next_pass(repo: TestRepo) {
    let home = repo.home_path().to_path_buf();
    let paths = format!(
        "[[pre-merge]]\nfmt = \"{}\"\n\n{WORKER_PATHS}",
        committing_gate(&home)
    );
    let toml = project_config(&home, &["worker"], &paths);
    let s = regate_scenario(repo, "", &toml);
    let moved = s.prepare_moves(&[&[Change::Write("docs/readme.md", "docs")]]);
    // The squash GitHub would make includes the gate's commit: make it on the
    // feature branch for the mock, then drop it so the gate makes it for real.
    std::fs::create_dir_all(s.wt.join("worker")).unwrap();
    std::fs::write(s.wt.join("worker/fmt.txt"), "fmt\n").unwrap();
    s.git_in_wt(&["add", "worker/fmt.txt"]);
    s.git_in_wt(&[
        "-c",
        "user.email=t@example.com",
        "-c",
        "user.name=t",
        "commit",
        "-q",
        "-m",
        "fmt",
    ]);
    s.mock_squash_onto(&moved);
    s.git_in_wt(&["reset", "-q", "--hard", "HEAD~1"]);

    let out = s.merge_gated(&[]);

    assert_eq!(s.runs("mover"), 2, "the gates ran twice: {}", stderr(&out));
    assert_eq!(
        s.runs("worker"),
        2,
        "the gate's own commit touched worker/ after worker last ran: {}",
        stderr(&out)
    );
}

#[rstest]
fn user_gate_sharing_a_declared_name_always_reruns(repo: TestRepo) {
    let toml = project_config(repo.home_path(), &["worker"], WORKER_PATHS);
    let user =
        gated_config(&count_gate(repo.home_path(), "user-worker")).replace("check", "worker");
    let s = regate_scenario(repo, &user, &toml);
    let moved = s.prepare_moves(&[&[Change::Write("docs/readme.md", "docs")]]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    s.assert_landed(&out);
    assert_eq!(
        s.runs("user-worker"),
        2,
        "the user gate re-ran: {}",
        stderr(&out)
    );
    assert_eq!(s.runs("worker"), 1, "the project gate was skipped");
}

#[rstest]
fn duplicate_gate_name_always_reruns(repo: TestRepo) {
    let home = repo.home_path().to_path_buf();
    let toml = format!(
        "[[pre-merge]]\nmover = \"{}\"\n\n[[pre-merge]]\nworker = \"{}\"\n\n\
[[pre-merge]]\nworker = \"{}\"\n\n{WORKER_PATHS}",
        mover_gate_command(&home, &home.join("prepared")),
        count_gate(&home, "worker"),
        count_gate(&home, "worker"),
    );
    let s = regate_scenario(repo, "", &toml);
    let moved = s.prepare_moves(&[&[Change::Write("docs/readme.md", "docs")]]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    s.assert_landed(&out);
    assert_eq!(s.runs("worker"), 4, "both ran twice: {}", stderr(&out));
}

#[rstest]
fn rename_into_a_declared_path_reruns_the_gate(repo: TestRepo) {
    let toml = project_config(repo.home_path(), &["worker"], WORKER_PATHS);
    let s = regate_scenario(repo, "", &toml);
    let moved = s.prepare_moves(&[&[Change::Rename("other/x.txt", "worker/x.txt")]]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    s.assert_landed(&out);
    assert_eq!(s.runs("worker"), 2, "{}", stderr(&out));
}

#[rstest]
fn rename_out_of_a_declared_path_reruns_the_gate(repo: TestRepo) {
    let toml = project_config(repo.home_path(), &["worker"], WORKER_PATHS);
    let s = regate_scenario(repo, "", &toml);
    let moved = s.prepare_moves(&[&[Change::Rename("worker/y.txt", "other/y.txt")]]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    s.assert_landed(&out);
    assert_eq!(s.runs("worker"), 2, "{}", stderr(&out));
}

#[rstest]
fn project_config_change_reruns_every_gate(repo: TestRepo) {
    let toml = project_config(repo.home_path(), &["worker"], WORKER_PATHS);
    let s = regate_scenario(repo, "", &toml);
    let moved = s.prepare_moves(&[&[Change::Write(".config/wt.toml", "# touched\n")]]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    s.assert_landed(&out);
    assert_eq!(s.runs("worker"), 2, "{}", stderr(&out));
}

#[rstest]
fn target_table_broken_mid_merge_fails_on_the_later_pass_before_any_push(repo: TestRepo) {
    let toml = project_config(repo.home_path(), &["worker"], WORKER_PATHS);
    let s = regate_scenario(repo, "", &toml);
    // The target advances while the gates run and its table no longer parses.
    let moved = s.prepare_moves(&[&[Change::Write(".config/wt.toml", "[pre-merge-paths\n")]]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    assert!(!out.status.success(), "must fail; stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("origin/main"), "names the target: {err}");
    assert!(err.contains("pre-merge-paths"), "{err}");
    assert_eq!(s.runs("mover"), 1, "pass 1 ran, pass 2 never did: {err}");
    assert_eq!(s.runs("worker"), 1, "{err}");
    assert!(!s.origin_has("feature"), "nothing was pushed");
    assert!(s.call_with("POST").is_none(), "no status posted");
}

#[rstest]
fn chain_of_advances_measures_from_where_the_gate_last_ran(repo: TestRepo) {
    let toml = project_config(repo.home_path(), &["worker"], WORKER_PATHS);
    let s = regate_scenario(repo, "", &toml);
    // Run 1 lands a docs commit, run 2 a worker commit: the second re-run must
    // see the worker path even though the gate was skipped on the first.
    let moved = s.prepare_moves(&[
        &[Change::Write("docs/readme.md", "docs")],
        &[Change::Write("worker/a.txt", "a")],
    ]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    s.assert_landed(&out);
    assert_eq!(s.runs("mover"), 3, "three gate passes: {}", stderr(&out));
    assert_eq!(s.runs("worker"), 2, "skipped on pass 2, ran on pass 3");
}

#[rstest]
#[case::empty_list("worker = []", "`worker` is an empty list")]
#[case::bad_glob("worker = [\"[\"]", "invalid glob `[`")]
#[case::parent_dir("worker = [\"a/../b\"]", "must not contain `..`")]
fn invalid_declaration_fails_before_any_gate(
    repo: TestRepo,
    #[case] declaration: &str,
    #[case] message: &str,
) {
    let toml = project_config(
        repo.home_path(),
        &["worker"],
        &format!("[pre-merge-paths]\n{declaration}\n"),
    );
    let s = regate_scenario(repo, "", &toml);
    s.mock_gh(MockResponse::exit(1));

    let out = s.merge_gated(&[]);

    s.assert_stopped_before_gates(&out, &["worker", message]);
}

#[rstest]
fn declaration_naming_no_gate_warns_and_the_merge_lands(repo: TestRepo) {
    let toml = project_config(
        repo.home_path(),
        &["worker"],
        "[pre-merge-paths]\nnope = [\"x\"]\n",
    );
    let s = regate_scenario(repo, "", &toml);
    let moved = s.prepare_moves(&[&[Change::Write("docs/readme.md", "docs")]]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    s.assert_landed(&out);
    assert!(stderr(&out).contains("declares `nope`"), "{}", stderr(&out));
    assert_eq!(s.runs("worker"), 2, "an undeclared gate re-runs");
}

#[rstest]
fn branch_narrowing_pre_merge_paths_still_reruns_the_gate(repo: TestRepo) {
    let home = repo.home_path().to_path_buf();
    let toml = project_config(&home, &["worker"], WORKER_PATHS);
    let s = regate_scenario(repo, "", &toml);
    // The branch declares `worker` depends on a path nothing touches; the
    // target's table says `worker/**`.
    let narrowed = project_config(
        &home,
        &["worker"],
        "[pre-merge-paths]\nworker = [\"nothing/**\"]\n",
    );
    s.commit_branch_config(&narrowed);
    let moved = s.prepare_moves(&[&[Change::Write("worker/a.txt", "a")]]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    s.assert_landed(&out);
    assert_eq!(s.runs("worker"), 2, "{}", stderr(&out));
}

#[rstest]
fn branch_adding_pre_merge_paths_skips_nothing(repo: TestRepo) {
    let home = repo.home_path().to_path_buf();
    let toml = project_config(&home, &["worker"], "");
    let s = regate_scenario(repo, "", &toml);
    s.commit_branch_config(&project_config(&home, &["worker"], WORKER_PATHS));
    let moved = s.prepare_moves(&[&[Change::Write("docs/readme.md", "docs")]]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    s.assert_landed(&out);
    assert_eq!(s.runs("worker"), 2, "{}", stderr(&out));
    assert!(
        !stderr(&out).contains("skipping worker"),
        "nothing is skippable: {}",
        stderr(&out)
    );
}

#[rstest]
fn branch_removing_pre_merge_paths_does_not_disable_the_target_skip(repo: TestRepo) {
    let home = repo.home_path().to_path_buf();
    let toml = project_config(&home, &["worker"], WORKER_PATHS);
    let s = regate_scenario(repo, "", &toml);
    s.commit_branch_config(&project_config(&home, &["worker"], ""));
    let moved = s.prepare_moves(&[&[Change::Write("docs/readme.md", "docs")]]);
    s.mock_squash_onto(&moved);

    let out = s.merge_gated(&[]);

    s.assert_landed(&out);
    assert_eq!(s.runs("worker"), 1, "{}", stderr(&out));
    assert!(stderr(&out).contains("skipping worker"), "{}", stderr(&out));
}
