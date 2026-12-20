//! End-to-end coverage for `reconcile_and_push` against a real GitHub sandbox
//! repo (BRW-J23HNY).
//!
//! Each test creates a throwaway `JonathanWorks/wt-e2e-<random>` repo via
//! [`SandboxRepo`], drives the appropriate pre-state, runs `wt merge main
//! --yes`, then asserts on the outcome (printed to stderr by `merge.rs`) and
//! the resulting GitHub state via `gh`.
//!
//! All tests are `#[ignore]`-gated. Opt in with:
//! ```bash
//! cargo test -- --ignored e2e_remote_reconcile
//! ```
//! and ensure `gh auth status` is logged in. The fixture deletes its repo on
//! `Drop` (best-effort).
//!
//! ## Offline equivalents (`merge_remote_squash.rs`)
//!
//! Every scenario here has an offline counterpart against a local bare origin and
//! a mock `gh`; those run in CI, these need credentials.
//!
//! | live test | offline test |
//! |---|---|
//! | `absent_first_push` | `human_github_origin_publishes_by_default` |
//! | `in_sync_already_pushed` | `in_sync_put_carries_head_sha` |
//! | `ahead_stops` | `a_commit_pushed_to_origin_before_the_merge_stops_before_the_gates_run` |
//! | `diverges_stops` | `diverged_origin_stops_before_the_gates_run_and_never_discards_the_commit` |
//! | `post_merge_hooks_and_cleanup` | `published_merge_runs_the_project_post_merge_hook` and `success_without_no_remove_starts_worktree_removal` |
//! | `local_ahead_preserves_late_commit` | `local_ahead_put_carries_pushed_head_sha` |
//!
//! The mapping is by scenario, not by assertion strength: several of the offline
//! tests check less than their live counterpart. `human_github_origin_publishes_by_default`
//! never sees the branch DELETE, `in_sync_put_carries_head_sha` asserts no
//! `AlreadyPushed` outcome string,
//! `local_ahead_put_carries_pushed_head_sha` asserts neither `FastForwardPushed`
//! nor that the late commit's content reached the target, and
//! `success_without_no_remove_starts_worktree_removal` only sees the removal
//! being announced, never the worktree being gone.

use crate::common::sandbox_repo::{SandboxRepo, require_gh_auth};
use crate::common::{wt_bin, wt_command};
use std::process::Command;

/// Per-test temp user config that opts the sandbox project into the v0.38
/// reconciliation path (`push_to_origin = true`). Held by the test for the lifetime of `wt merge` so the file
/// pointed to by `WORKTRUNK_CONFIG_PATH` doesn't disappear mid-invocation.
struct E2eEnv {
    config_path: tempfile::NamedTempFile,
}

impl E2eEnv {
    fn new(sandbox: &SandboxRepo) -> Self {
        let project_id = format!("github.com/{}", sandbox.full_name);
        let body = format!(
            r#"[projects."{project_id}".merge]
push_to_origin = true
auto_open_pr_if_missing = true
draft = false
"#
        );
        let mut file = tempfile::NamedTempFile::new().expect("create temp config");
        std::io::Write::write_all(&mut file, body.as_bytes()).expect("write config");
        Self { config_path: file }
    }
}

fn make_feature_worktree(sandbox: &SandboxRepo, branch: &str) -> std::path::PathBuf {
    // Use plain git worktree add since `wt switch --create` would touch
    // post-start hooks that aren't relevant here. Worktree path mirrors what
    // `wt` would produce (`.worktrees/<branch>`).
    let wt_path = sandbox.clone_path.join(".worktrees").join(branch);
    sandbox.git(&[
        "worktree",
        "add",
        "-b",
        branch,
        wt_path.to_str().unwrap(),
        "main",
    ]);
    // Identity inside the worktree (worktrees inherit local config but
    // explicitness avoids surprises if global identity isn't set).
    Command::new("git")
        .args(["config", "user.email", "wt-e2e@example.com"])
        .current_dir(&wt_path)
        .status()
        .unwrap();
    Command::new("git")
        .args(["config", "user.name", "wt-e2e"])
        .current_dir(&wt_path)
        .status()
        .unwrap();
    wt_path
}

fn commit_in(path: &std::path::Path, file: &str, content: &str, message: &str) {
    std::fs::write(path.join(file), content).expect("write file");
    Command::new("git")
        .args(["add", file])
        .current_dir(path)
        .status()
        .expect("git add");
    Command::new("git")
        .args(["commit", "--quiet", "-m", message])
        .current_dir(path)
        .status()
        .expect("git commit");
}

fn run_wt_merge(sandbox: &SandboxRepo, env: &E2eEnv, wt_path: &std::path::Path) -> (String, i32) {
    let output = wt_command()
        .current_dir(wt_path)
        .env("WORKTRUNK_CONFIG_PATH", env.config_path.path())
        .args(["merge", "main", "--yes", "--no-hooks"])
        .output()
        .expect("wt merge");
    let _ = sandbox; // keep sandbox alive for the duration of the call
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let combined = format!("{stdout}\n{stderr}");
    (combined, output.status.code().unwrap_or(-1))
}

fn assert_outcome_contains(combined: &str, needle: &str) {
    assert!(
        combined.contains(needle),
        "expected `{needle}` in wt merge output; got:\n{combined}"
    );
}

/// BRW-J59NF4: after `wt merge` squash-finalizes via GitHub, the main
/// worktree's index + working tree must match HEAD. `git update-ref` alone
/// only moves the branch pointer; without an explicit resync the merged
/// files show up as "modified" in `git status` and any tooling that reads
/// the working tree (e.g. `cargo install --path .`) silently uses stale code.
fn assert_main_worktree_clean_after_merge(sandbox: &SandboxRepo) {
    let output = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&sandbox.clone_path)
        .output()
        .expect("git status");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let dirty: Vec<_> = stdout
        .lines()
        // The .worktrees/ dir is intentionally untracked (per repo .gitignore
        // in real fleets); accept any "??" entries pointing at it. All other
        // status lines indicate the BRW-J59NF4 stale-state bug.
        .filter(|l| !l.is_empty() && !l.starts_with("?? .worktrees/"))
        .collect();
    assert!(
        dirty.is_empty(),
        "main worktree should be clean after squash-finalize (BRW-J59NF4); \
         got:\n{}",
        dirty.join("\n"),
    );
}

// ============================================================================
// 1. Absent — fresh feature branch, never pushed → FirstPush
// ============================================================================
#[test]
#[ignore = "requires gh auth + creates a real GitHub repo; run via `cargo test -- --ignored`"]
fn e2e_remote_reconcile_absent_first_push() {
    require_gh_auth();
    let _ = wt_bin(); // confirm the binary exists before paying repo-creation cost
    let sandbox = SandboxRepo::new();
    let env = E2eEnv::new(&sandbox);

    let wt_path = make_feature_worktree(&sandbox, "feat/absent");
    commit_in(&wt_path, "feature.txt", "feature\n", "feat: add feature");

    let (out, code) = run_wt_merge(&sandbox, &env, &wt_path);
    assert_eq!(code, 0, "wt merge expected to succeed; got:\n{out}");
    assert_outcome_contains(&out, "FirstPush");
    assert_main_worktree_clean_after_merge(&sandbox);

    // Feature branch deleted on origin (gh api returns 404 once it's gone).
    let raw = Command::new("gh")
        .args([
            "api",
            &format!("repos/{}/git/refs/heads/feat/absent", sandbox.full_name),
        ])
        .output()
        .expect("gh api spawn");
    assert!(
        !raw.status.success(),
        "feature branch should have been deleted on origin (gh api stderr: {})",
        String::from_utf8_lossy(&raw.stderr).trim()
    );
}

// ============================================================================
// 2. InSync — pushed, local matches remote → AlreadyPushed
// ============================================================================
#[test]
#[ignore = "requires gh auth + creates a real GitHub repo; run via `cargo test -- --ignored`"]
fn e2e_remote_reconcile_in_sync_already_pushed() {
    require_gh_auth();
    let sandbox = SandboxRepo::new();
    let env = E2eEnv::new(&sandbox);

    let wt_path = make_feature_worktree(&sandbox, "feat/insync");
    commit_in(&wt_path, "feature.txt", "feature\n", "feat: add feature");

    // Push the feature branch ourselves so wt observes RemoteState::InSync.
    Command::new("git")
        .args(["push", "--quiet", "-u", "origin", "feat/insync"])
        .current_dir(&wt_path)
        .status()
        .unwrap();

    let (out, code) = run_wt_merge(&sandbox, &env, &wt_path);
    assert_eq!(code, 0, "wt merge expected to succeed; got:\n{out}");
    assert_outcome_contains(&out, "AlreadyPushed");
    assert_main_worktree_clean_after_merge(&sandbox);
}

// ============================================================================
// 3. Ahead — remote received commits while we worked → wt stops, names them
// ============================================================================
#[test]
#[ignore = "requires gh auth + creates a real GitHub repo; run via `cargo test -- --ignored`"]
fn e2e_remote_reconcile_ahead_stops_and_names_the_commit() {
    require_gh_auth();
    let sandbox = SandboxRepo::new();
    let env = E2eEnv::new(&sandbox);

    let wt_path = make_feature_worktree(&sandbox, "feat/ahead");
    commit_in(&wt_path, "feature.txt", "feature v1\n", "feat: v1");
    Command::new("git")
        .args(["push", "--quiet", "-u", "origin", "feat/ahead"])
        .current_dir(&wt_path)
        .status()
        .unwrap();

    // Simulate "someone pushed to origin" by pushing a second commit from a
    // sibling clone path, then resetting our local copy back so we look behind.
    let sibling = tempfile::tempdir().unwrap();
    Command::new("git")
        .args(["clone", "--quiet", &sandbox.clone_url])
        .arg(sibling.path().join("clone"))
        .status()
        .unwrap();
    let sibling_clone = sibling.path().join("clone");
    Command::new("git")
        .args(["config", "user.email", "wt-e2e@example.com"])
        .current_dir(&sibling_clone)
        .status()
        .unwrap();
    Command::new("git")
        .args(["config", "user.name", "wt-e2e"])
        .current_dir(&sibling_clone)
        .status()
        .unwrap();
    Command::new("git")
        .args(["checkout", "-q", "feat/ahead"])
        .current_dir(&sibling_clone)
        .status()
        .unwrap();
    commit_in(&sibling_clone, "sibling.txt", "sibling\n", "feat: sibling");
    Command::new("git")
        .args(["push", "--quiet", "origin", "feat/ahead"])
        .current_dir(&sibling_clone)
        .status()
        .unwrap();

    // Local lacks the sibling commit; wt never folds it in: it stops and says so.
    let (out, code) = run_wt_merge(&sandbox, &env, &wt_path);
    assert_ne!(code, 0, "wt merge expected to stop; got:\n{out}");
    assert_outcome_contains(&out, "feat: sibling");
    assert_outcome_contains(&out, "git pull");
}

// ============================================================================
// 4. Diverges — local squash differs from origin's history → wt stops, names
//    origin's commits, touches nothing
// ============================================================================
#[test]
#[ignore = "requires gh auth + creates a real GitHub repo; run via `cargo test -- --ignored`"]
fn e2e_remote_reconcile_diverges_stops_and_names_origin_commits() {
    require_gh_auth();
    let sandbox = SandboxRepo::new();
    let env = E2eEnv::new(&sandbox);

    let wt_path = make_feature_worktree(&sandbox, "feat/diverge");
    // Two commits pushed to origin first…
    commit_in(&wt_path, "a.txt", "a\n", "feat: a");
    commit_in(&wt_path, "b.txt", "b\n", "feat: b");
    Command::new("git")
        .args(["push", "--quiet", "-u", "origin", "feat/diverge"])
        .current_dir(&wt_path)
        .status()
        .unwrap();
    // …then locally squash to one commit. Origin now has 2 commits, local has 1.
    Command::new("git")
        .args(["reset", "--soft", "HEAD~2"])
        .current_dir(&wt_path)
        .status()
        .unwrap();
    Command::new("git")
        .args(["commit", "--quiet", "-m", "feat: squashed a+b"])
        .current_dir(&wt_path)
        .status()
        .unwrap();

    let (out, code) = run_wt_merge(&sandbox, &env, &wt_path);
    assert_ne!(code, 0, "wt merge expected to stop; got:\n{out}");
    assert_outcome_contains(&out, "feat: a");
    assert_outcome_contains(&out, "feat: b");
    assert_outcome_contains(&out, "git pull");
}

// ============================================================================
// BRW-XZZCYC: the reconcile path must run the post-reconcile pipeline (cleanup
// + post-merge hooks), not short-circuit past it. Before the fix, a
// push_to_origin merge returned early after the provider squash-merge, so the
// feature worktree was never removed and [[post-merge]] hooks (e.g. deploy)
// never ran. This drives a real reconcile merge with a project post-merge hook
// and asserts both the sentinel and the worktree cleanup.
// ============================================================================
#[test]
#[ignore = "requires gh auth + creates a real GitHub repo; run via `cargo test -- --ignored`"]
fn e2e_reconcile_runs_post_merge_hooks_and_cleanup() {
    require_gh_auth();
    let _ = wt_bin();

    let sandbox = SandboxRepo::new();
    let env = E2eEnv::new(&sandbox);

    // Project config: a post-merge hook that drops a sentinel (absolute path so
    // the destination-worktree cwd is irrelevant).
    let sentinel = sandbox.clone_path.join("post-merge-ran.sentinel");
    let wt_toml = format!(
        "[[post-merge]]\nsentinel = \"touch {}\"\n",
        sentinel.to_str().unwrap()
    );
    std::fs::create_dir_all(sandbox.clone_path.join(".config")).expect("mkdir .config");
    std::fs::write(sandbox.clone_path.join(".config/wt.toml"), wt_toml).expect("write wt.toml");
    sandbox.git(&["add", ".config/wt.toml"]);
    sandbox.git(&["commit", "--quiet", "-m", "add post-merge hook"]);
    sandbox.git(&["push", "--quiet", "origin", "main"]);

    let wt_path = make_feature_worktree(&sandbox, "feat/post-merge-hooks");
    commit_in(&wt_path, "x.txt", "hello", "feat: add x");

    // Merge WITH hooks enabled (no `--no-hooks`), pre-approved via `--yes`.
    let output = wt_command()
        .current_dir(&wt_path)
        .env("WORKTRUNK_CONFIG_PATH", env.config_path.path())
        .args(["merge", "main", "--yes"])
        .output()
        .expect("wt merge");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // A fresh single-commit branch is a FirstPush (no local squash, no divergence).
    assert_outcome_contains(&combined, "FirstPush");
    assert!(
        sentinel.exists(),
        "post-merge hook did not run after reconcile merge (BRW-XZZCYC); output:\n{combined}"
    );
    assert!(
        !wt_path.exists(),
        "feature worktree was not cleaned up after reconcile merge (BRW-XZZCYC); output:\n{combined}"
    );
    assert_main_worktree_clean_after_merge(&sandbox);
}

// ============================================================================
// BRW-GMDDRC: a commit added AFTER the PR was pushed must be preserved. With no
// local squash, this is a clean fast-forward (LocalAhead → FastForwardPushed),
// the late commit is pushed, and the provider squashes the COMPLETE set — no
// silent drop, no commit-loss guard needed.
// ============================================================================
#[test]
#[ignore = "requires gh auth + creates a real GitHub repo; run via `cargo test -- --ignored`"]
fn e2e_reconcile_local_ahead_preserves_late_commit() {
    require_gh_auth();
    let sandbox = SandboxRepo::new();
    let env = E2eEnv::new(&sandbox);

    let wt_path = make_feature_worktree(&sandbox, "feat/late-commit");
    commit_in(&wt_path, "a.txt", "a\n", "feat: a");
    // Push the branch (PR exists)…
    Command::new("git")
        .args(["push", "--quiet", "-u", "origin", "feat/late-commit"])
        .current_dir(&wt_path)
        .status()
        .unwrap();
    // …then add a SECOND commit after the push (the dropped-commit scenario).
    commit_in(&wt_path, "b.txt", "b-late\n", "feat: b late");

    let (out, code) = run_wt_merge(&sandbox, &env, &wt_path);
    assert_eq!(code, 0, "wt merge expected to succeed; got:\n{out}");
    // Clean fast-forward, NOT a stale remote-squash of the pre-push PR branch.
    assert_outcome_contains(&out, "FastForwardPushed");
    assert_main_worktree_clean_after_merge(&sandbox);

    // The late commit's content must be on main (it was NOT dropped).
    let main_b = Command::new("git")
        .args(["show", "main:b.txt"])
        .current_dir(&sandbox.clone_path)
        .output()
        .expect("git show main:b.txt");
    assert!(
        main_b.status.success() && String::from_utf8_lossy(&main_b.stdout).contains("b-late"),
        "late commit b.txt was dropped from main; wt merge output:\n{out}"
    );
}
