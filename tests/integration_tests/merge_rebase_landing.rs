//! `wt merge --rebase-landing`, driven against a local bare origin and a fake
//! `gh`, in the style of `merge_remote_squash`.
//!
//! 1. Every refusal that needs no gate result stops before anything is
//!    committed, gated, pushed or merged: flag without the project key, not
//!    publishing, dirty tree, origin already holding the branch, a draft or
//!    no-auto-open config, `allow_rebase_merge` off or missing, gates off or
//!    absent, a stale base, a wrong `--expect-commits`, a hold marker.
//! 2. A PR a rebase landing opened is never squashed by a plain run.
//! 3. The PUT is `merge_method=rebase`, bound to the gated head, with no title.
//! 4. A base that moved before the PUT (or before a retry) abandons the attempt:
//!    PR closed, remote branch deleted only while it still holds the gated head,
//!    local branch kept.
//! 5. Transient PUT errors retry; an unclear failure reads the PR's merged state
//!    and either continues from the merge commit or abandons.
//! 6. After landing, `tip~N` must equal the recorded base and every landed commit
//!    must carry the gated commit's tree, message, author and author date. A
//!    mismatch exits 3, writes the hold marker and keeps the remote branch; a
//!    cleanup failure exits 4.
//!
//! The fake `gh` publishes the rebase GitHub would perform (a cherry-pick of the
//! gated commits onto origin's target) as a side effect of the merge PUT. Its
//! behaviour is steered per run through `LAND_*` environment variables.

use super::merge_remote_squash::{Scenario, gated_config, github_scenario_on, sha_arg, stderr};
use crate::common::{
    TestRepo,
    mock_commands::{MockConfig, MockResponse},
    repo, workspace_bin,
};
use rstest::rstest;
use std::process::Output;

const KEY: &str = "[merge]\nrebase-landing = true\n";

/// Which gh answers a run gets and how the fake rebase misbehaves.
struct Land {
    /// `allow_rebase_merge` as GitHub reports it.
    allow_rebase: &'static str,
    /// Body `gh pr list` prints (the PR number list and the body query share it).
    pr_list: &'static str,
    /// Extra args to `wt merge`.
    args: Vec<&'static str>,
    env: Vec<(&'static str, String)>,
}

impl Default for Land {
    fn default() -> Self {
        Self {
            allow_rebase: "true",
            pr_list: "",
            args: vec!["--rebase-landing"],
            env: Vec::new(),
        }
    }
}

impl Land {
    fn env(mut self, k: &'static str, v: &str) -> Self {
        self.env.push((k, v.to_string()));
        self
    }

    fn args(mut self, a: &[&'static str]) -> Self {
        self.args.extend_from_slice(a);
        self
    }
}

/// A repo whose origin carries the project key (when `key`), a two-commit
/// `feature` worktree and the user config `user_config` (the gates).
fn landing_scenario(mut repo: TestRepo, key: bool, user_config: &str) -> Scenario {
    repo.setup_remote("main");
    if key {
        // Committed on main before the feature worktree exists, so the branch
        // sits on the target that carries the key.
        repo.write_project_config(KEY);
        repo.run_git(&["add", "-A"]);
        repo.run_git(&["commit", "-q", "-m", "enable rebase landing"]);
        repo.run_git(&["push", "-q", "origin", "main"]);
    }
    let s = github_scenario_on(repo, user_config);
    s.repo
        .commit_in_worktree(&s.wt, "b.txt", "b", "commit B\n\nbody of B");
    s
}

/// A gate that leaves a trace in the git directory, so a test can tell whether
/// the gates ran at all.
fn gated() -> String {
    gated_config("touch \\\"$(git rev-parse --path-format=absolute --git-common-dir)/gate-ran\\\"")
}

impl Scenario {
    /// Write the fake `gh`.
    fn install_landing_gh(&self, allow_rebase: &str, pr_list: &str) {
        assert!(
            workspace_bin("mock-stub").exists(),
            "mock-stub is not built; run `cargo build -p mock-stub`"
        );
        let bin = self.repo.mock_bin_path().expect("mock bin dir");
        MockConfig::new("gh")
            .version("gh version 2.0.0 (mock)")
            .command("auth", MockResponse::exit(0))
            .command(
                "pr list",
                MockResponse::output(if pr_list.is_empty() { "\n" } else { pr_list }),
            )
            .command("pr close", MockResponse::exit(0))
            .command(
                "pr create",
                MockResponse::output("https://github.com/o/r/pull/18\n"),
            )
            .command(
                "api repos/:owner/:repo --jq",
                MockResponse::output(allow_rebase),
            )
            .command("api -X POST", MockResponse::exit(0))
            .command("api -X PUT", MockResponse::exit(0))
            .command("api -X DELETE", MockResponse::exit(0))
            .command("_default", MockResponse::exit(1))
            .write(bin);

        let wrapper = bin.join("gh");
        let stub = std::fs::read_link(&wrapper).expect("mock gh is a symlink to mock-stub");
        let real_dir = bin.join("real-gh");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real = real_dir.join("gh");
        let _ = std::fs::remove_file(&real);
        std::os::unix::fs::symlink(stub, &real).unwrap();
        std::fs::remove_file(&wrapper).unwrap();

        let work = self.repo.home_path().join("landing-work");
        std::fs::create_dir_all(&work).unwrap();
        let script = format!(
            r#"#!/bin/sh
real='{real}'
origin='{origin}'
work='{work}'
counter="$work/put-count"
git_as() {{ git -c user.name=gh -c user.email=gh@example.com "$@"; }}

# Rebase-merge $1 onto origin's main the way GitHub does, printing the new tip.
publish() {{
  head="$1"
  unset GIT_TRACE
  n=$(cat "$counter")
  clone="$work/clone-$n"
  git clone -q "$origin" "$clone" || return 1
  cd "$clone" || return 1
  commits=$(git rev-list --reverse "$head" "^origin/main")
  if [ "$LAND_MODE" = base-moved ]; then
    echo r > racer.txt
    git add racer.txt
    git_as commit -q -m racer
    git push -q origin HEAD:refs/heads/main || return 1
  fi
  for c in $commits; do
    git_as cherry-pick "$c" > /dev/null || return 1
  done
  if [ "$LAND_MODE" = tree-mismatch ]; then
    echo x > extra.txt
    git add extra.txt
    git_as commit -q --amend --no-edit
  fi
  if [ "$LAND_MODE" = message-mismatch ]; then
    git_as commit -q --amend -m "a different message"
  fi
  if [ "$LAND_MODE" = author-mismatch ]; then
    git_as commit -q --amend --no-edit --author="Someone Else <else@example.com>"
  fi
  if [ "$LAND_MODE" = date-mismatch ]; then
    git_as commit -q --amend --no-edit --date="2001-02-03T04:05:06+0000"
  fi
  git push -q origin HEAD:refs/heads/main || return 1
  git rev-parse HEAD
}}

case "$*" in
"api -X PUT "*)
  n=$(cat "$counter" 2>/dev/null || echo 0)
  n=$((n + 1))
  echo "$n" > "$counter"
  "$real" "$@" > /dev/null 2>&1
  if [ -n "$LAND_MARKER" ] && [ -f "$LAND_MARKER" ]; then head -1 "$LAND_MARKER" > "$work/marker-seen"; fi
  if [ -n "$LAND_DIRTY" ]; then echo x > "$LAND_DIRTY/dirty-after-landing.txt"; fi
  for a in "$@"; do case "$a" in sha=*) head="${{a#sha=}}" ;; esac; done
  failing=0
  if [ "$n" -le "${{LAND_FAILS:-0}}" ]; then failing=1; fi
  if [ "$failing" -eq 1 ] && [ "$LAND_PUBLISH_ON_FAIL" != 1 ]; then
    if [ -n "$LAND_MOVE_AFTER_FIRST_PUT" ] && [ "$n" -eq 1 ]; then
      unset GIT_TRACE
      racer="$work/racer-after-put"
      git clone -q "$origin" "$racer"
      echo r > "$racer/racer.txt"
      git -C "$racer" add racer.txt
      git_as -C "$racer" commit -q -m racer
      git -C "$racer" push -q origin HEAD:refs/heads/main
    fi
    echo "${{LAND_FAIL_ERR:-gh: Bad Gateway (HTTP 502)}}" >&2
    exit 1
  fi
  tip=$(publish "$head") || {{ echo "fake gh: publishing failed" >&2; exit 97; }}
  if [ "$failing" -eq 1 ]; then
    echo "${{LAND_FAIL_ERR:-gh: Bad Gateway (HTTP 502)}}" >&2
    exit 1
  fi
  printf '%s' "$tip"
  ;;
"api -X POST "*)
  "$real" "$@"
  rc=$?
  if [ -n "$LAND_MOVE_ON_POST" ]; then
    unset GIT_TRACE
    clone="$work/racer-clone"
    git clone -q "$origin" "$clone"
    echo r > "$clone/racer.txt"
    git -C "$clone" add racer.txt
    git -C "$clone" -c user.name=gh -c user.email=gh@example.com commit -q -m racer
    git -C "$clone" push -q origin HEAD:refs/heads/main
  fi
  if [ -n "$LAND_INTRUDE" ]; then
    unset GIT_TRACE
    clone="$work/intruder-clone"
    git clone -q "$origin" "$clone"
    git -C "$clone" checkout -q feature
    echo i > "$clone/intruder.txt"
    git -C "$clone" add intruder.txt
    git -C "$clone" -c user.name=i -c user.email=i@example.com commit -q -m intruder
    git -C "$clone" push -q origin feature
  fi
  exit "$rc"
  ;;
"api repos/:owner/:repo/pulls/"*)
  "$real" "$@" > /dev/null 2>&1
  case "${{LAND_STATE:-unmerged}}" in
    merged) echo "true $(git --git-dir="$origin" rev-parse refs/heads/main)" ;;
    unmerged) echo "false null" ;;
    *) echo "fake gh: cannot read the PR" >&2; exit 1 ;;
  esac
  ;;
"api -X DELETE "*)
  exec "$real" "$@"
  ;;
*) exec "$real" "$@" ;;
esac
"#,
            real = real.display(),
            origin = self.repo.remote_path().expect("bare origin").display(),
            work = work.display(),
        );
        std::fs::write(&wrapper, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Install the fake gh for `land` and run `wt merge` with hooks on.
    fn land(&self, land: Land) -> Output {
        self.install_landing_gh(land.allow_rebase, land.pr_list);
        let mut cmd = self.repo.wt_command();
        cmd.args(["merge", "main", "--yes", "--no-remove"])
            .args(&land.args)
            .env("MOCK_CALL_LOG", &self.call_log)
            .env("WORKTRUNK_TEST_LANDING_RETRY_DELAY_MS", "1")
            .current_dir(&self.wt);
        for (k, v) in &land.env {
            cmd.env(k, v);
        }
        cmd.output().expect("wt merge")
    }

    fn put_calls(&self) -> usize {
        self.calls()
            .iter()
            .filter(|c| c.contains(&"PUT".to_string()))
            .count()
    }

    fn closed_pr(&self) -> bool {
        self.calls().iter().any(|c| {
            c.first().map(String::as_str) == Some("pr")
                && c.get(1).map(String::as_str) == Some("close")
        })
    }

    fn hold_marker(&self) -> std::path::PathBuf {
        let common = self.git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]);
        std::path::Path::new(&common).join("wt-rebase-landing-hold")
    }

    fn feature_commits(&self) -> Vec<String> {
        self.git_in_wt(&["rev-list", "--reverse", "origin/main..HEAD"])
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// A refusal that comes before any gate: nothing ran, nothing was pushed.
    fn assert_refused_before_gates(&self, out: &Output, needle: &str) {
        self.assert_nothing_happened(out, needle);
        assert!(!self.gates_ran(), "the gates must not have run");
    }

    fn gates_ran(&self) -> bool {
        let common = self.git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]);
        std::path::Path::new(&common).join("gate-ran").exists()
    }

    fn assert_nothing_happened(&self, out: &Output, needle: &str) {
        assert!(
            !out.status.success(),
            "must refuse; stderr: {}",
            stderr(out)
        );
        let err = stderr(out);
        assert!(err.contains(needle), "wanted {needle:?} in: {err}");
        assert!(self.put_call().is_none(), "no PUT: {:?}", self.calls());
        assert!(!self.has_delete(), "no DELETE: {:?}", self.calls());
        assert!(!self.origin_has("feature"), "nothing pushed");
        assert!(
            !self
                .calls()
                .iter()
                .any(|c| c.first().map(String::as_str) == Some("pr")
                    && c.get(1).map(String::as_str) == Some("create")),
            "no PR opened: {:?}",
            self.calls()
        );
    }
}

// ---- Refusals before any gate, push or merge ----

#[rstest]
fn flag_without_the_project_key_refuses(repo: TestRepo) {
    let s = landing_scenario(repo, false, &gated());
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);

    let out = s.land(Land::default());

    s.assert_refused_before_gates(&out, "rebase-landing = true");
    assert_eq!(
        s.git_in_wt(&["rev-parse", "HEAD"]),
        head,
        "nothing committed"
    );
}

#[rstest]
fn key_on_the_branch_but_not_on_the_target_refuses(repo: TestRepo) {
    let s = landing_scenario(repo, false, &gated());
    // The branch switches the key on for itself; origin/main does not have it.
    std::fs::create_dir_all(s.wt.join(".config")).unwrap();
    std::fs::write(s.wt.join(".config/wt.toml"), KEY).unwrap();
    s.repo.run_git_in(&s.wt, &["add", "-A"]);
    s.repo
        .run_git_in(&s.wt, &["commit", "-q", "-m", "enable it"]);

    let out = s.land(Land::default());

    s.assert_refused_before_gates(&out, "rebase-landing = true");
}

#[rstest]
fn not_publishing_refuses(repo: TestRepo) {
    let s = landing_scenario(
        repo,
        true,
        &format!("[merge]\npush_to_origin = false\n{}", gated()),
    );

    let out = s.land(Land::default());

    s.assert_refused_before_gates(&out, "publishes through GitHub");
}

#[rstest]
fn gates_off_refuses(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    let out = s.land(Land::default().args(&["--no-hooks"]));

    s.assert_refused_before_gates(&out, "pre-merge gates");
}

#[rstest]
fn dirty_tree_refuses_without_committing(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    std::fs::write(s.wt.join("dirty.txt"), "uncommitted").unwrap();
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);

    let out = s.land(Land::default());

    s.assert_refused_before_gates(&out, "uncommitted changes");
    assert_eq!(s.git_in_wt(&["rev-parse", "HEAD"]), head, "no commit made");
}

#[rstest]
fn origin_already_holding_the_branch_refuses(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    s.repo
        .run_git_in(&s.wt, &["push", "-u", "origin", "feature"]);

    let out = s.land(Land::default());

    assert!(!out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("already holds 'feature'"),
        "{}",
        stderr(&out)
    );
    assert!(s.put_call().is_none() && !s.has_delete(), "{:?}", s.calls());
}

#[rstest]
#[case::draft("[merge]\ndraft = true\n")]
#[case::no_auto_open("[merge]\nauto_open_pr_if_missing = false\n")]
fn draft_or_no_auto_open_refuses(repo: TestRepo, #[case] merge: &str) {
    let s = landing_scenario(repo, true, &format!("{merge}{}", gated()));

    let out = s.land(Land::default());

    s.assert_refused_before_gates(&out, "opens a ready PR of its own");
}

#[rstest]
#[case::off("false")]
#[case::missing("")]
fn allow_rebase_merge_off_or_missing_refuses(repo: TestRepo, #[case] reported: &'static str) {
    let s = landing_scenario(repo, true, &gated());

    let out = s.land(Land {
        allow_rebase: reported,
        ..Land::default()
    });

    s.assert_refused_before_gates(&out, "does not allow rebase merging");
}

#[rstest]
fn no_gate_running_refuses_before_the_push(repo: TestRepo) {
    let s = landing_scenario(repo, true, "");

    let out = s.land(Land::default());

    s.assert_nothing_happened(&out, "no pre-merge gate ran");
}

#[rstest]
fn expect_commits_mismatch_refuses_before_the_push(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    let out = s.land(Land::default().args(&["--expect-commits", "3"]));

    s.assert_nothing_happened(&out, "--expect-commits 3, but the branch holds 2");
}

#[rstest]
fn expect_commits_needs_the_flag(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    let out = s.land(Land {
        args: vec!["--expect-commits", "2"],
        ..Land::default()
    });

    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("--rebase-landing"),
        "{}",
        stderr(&out)
    );
    assert!(s.put_call().is_none());
}

#[rstest]
fn a_merge_commit_on_the_branch_refuses(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    s.repo
        .run_git_in(&s.wt, &["checkout", "-q", "-b", "side", "HEAD~1"]);
    s.repo.commit_in_worktree(&s.wt, "side.txt", "s", "side");
    s.repo.run_git_in(&s.wt, &["checkout", "-q", "feature"]);
    s.repo.run_git_in(
        &s.wt,
        &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
    );

    let out = s.land(Land::default());

    s.assert_nothing_happened(&out, "merge commit");
}

#[rstest]
fn a_moved_target_refuses_instead_of_being_brought_in(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    // Origin's main moves after the branch was cut, before wt looks.
    let clone = s.repo.home_path().join("other");
    let origin = s.repo.remote_path().unwrap().to_path_buf();
    s.repo.run_git(&[
        "clone",
        "-q",
        origin.to_str().unwrap(),
        clone.to_str().unwrap(),
    ]);
    s.repo
        .run_git_in(&clone, &["config", "user.email", "t@example.com"]);
    s.repo.run_git_in(&clone, &["config", "user.name", "t"]);
    s.repo
        .commit_in_worktree(&clone, "moved.txt", "m", "main moved");
    s.repo
        .run_git_in(&clone, &["push", "-q", "origin", "HEAD:main"]);
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);

    let out = s.land(Land::default());

    s.assert_nothing_happened(&out, "ahead of this branch");
    assert_eq!(
        s.git_in_wt(&["rev-parse", "HEAD"]),
        head,
        "branch not rebased"
    );
}

#[rstest]
fn a_hold_marker_refuses_a_rebase_landing_and_prints_it(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    std::fs::write(s.hold_marker(), "rebase landing HOLD\npr: 9\n").unwrap();

    let out = s.land(Land::default());

    s.assert_nothing_happened(&out, "rebase landing HOLD");
    assert!(
        stderr(&out).contains("remove that file yourself"),
        "{}",
        stderr(&out)
    );
}

#[rstest]
fn an_unreadable_hold_marker_counts_as_present(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    // A directory in the marker's place cannot be read as a file.
    std::fs::create_dir(s.hold_marker()).unwrap();

    let out = s.land(Land::default());

    s.assert_nothing_happened(&out, "could not be read");
}

#[rstest]
fn a_hold_marker_does_not_stop_a_plain_squash_merge(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    std::fs::write(s.hold_marker(), "rebase landing HOLD\n").unwrap();
    // No PUT answer is needed: the run must get as far as the PUT.
    let out = s.land(Land {
        args: vec![],
        ..Land::default()
    });

    assert!(!stderr(&out).contains("on hold"), "{}", stderr(&out));
    assert!(
        s.put_call().is_some(),
        "reached the squash PUT: {:?}",
        s.calls()
    );
}

// ---- The marker keeps a plain run from squashing a rebase PR ----

#[rstest]
fn a_squash_run_refuses_a_pr_marked_for_rebase_landing(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    s.repo
        .run_git_in(&s.wt, &["push", "-u", "origin", "feature"]);

    let out = s.land(Land {
        pr_list: "Auto-opened.\n\nwt-landing: rebase\n",
        args: vec![],
        ..Land::default()
    });

    assert!(!out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("wt-landing: rebase"),
        "{}",
        stderr(&out)
    );
    assert!(
        stderr(&out).contains("collapse its commits"),
        "{}",
        stderr(&out)
    );
    assert!(s.put_call().is_none(), "{:?}", s.calls());
}

// ---- Landing ----

#[rstest]
fn rebase_landing_lands_every_commit_and_reports_the_map(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);
    let gated_commits = s.feature_commits();
    assert_eq!(gated_commits.len(), 2);
    let base = s.git(&["rev-parse", "origin/main"]);

    let out = s.land(Land::default().args(&["--expect-commits", "2", "--format", "json"]));

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let put = s.put_call().expect("PUT recorded");
    assert!(put.contains(&"merge_method=rebase".to_string()), "{put:?}");
    assert_eq!(
        sha_arg(&put),
        Some(head.as_str()),
        "bound to the gated head: {put:?}"
    );
    assert!(
        !put.iter()
            .any(|a| a.starts_with("commit_title") || a.starts_with("commit_message")),
        "no title: {put:?}"
    );
    assert!(!put.contains(&"merge_method=squash".to_string()), "{put:?}");
    let create = s.call_with("create").expect("PR created");
    assert!(
        create.iter().any(|a| a.contains("wt-landing: rebase")),
        "PR body carries the marker: {create:?}"
    );

    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    // One JSON document, not an event stream.
    let event: serde_json::Value =
        serde_json::from_str(&stdout).expect("stdout is exactly one JSON document");
    assert_eq!(event["landing"], "rebase");
    assert_eq!(event["pr"], 18);
    assert_eq!(event["base"], base);
    assert_eq!(event["committed"], false);
    let landed = event["landed"].as_array().expect("map");
    assert_eq!(landed.len(), 2);
    for (entry, gated_sha) in landed.iter().zip(&gated_commits) {
        assert_eq!(entry["gated"], gated_sha.as_str());
        assert_ne!(entry["landed"], serde_json::Value::Null);
    }
    assert_eq!(event["tip"], s.origin_main());
    assert_eq!(
        landed[1]["landed"],
        s.origin_main(),
        "the last landed commit is the tip"
    );
    // The landed history is the gated history, one commit each.
    let subjects = s.git(&["log", "--format=%s", "-2", "origin/main"]);
    assert_eq!(
        subjects.lines().collect::<Vec<_>>(),
        ["commit B", "commit A"]
    );
    assert!(
        !s.origin_has("feature"),
        "remote branch deleted after verification"
    );
    assert!(!s.hold_marker().exists(), "no hold marker");
}

#[rstest]
fn a_squash_run_without_the_flag_still_squashes(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    let _ = s.land(Land {
        args: vec![],
        ..Land::default()
    });

    let put = s.put_call().expect("PUT recorded");
    assert!(put.contains(&"merge_method=squash".to_string()), "{put:?}");
}

// ---- Base moved before the PUT ----

#[rstest]
fn a_base_that_moves_before_the_put_abandons_the_attempt(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);

    let out = s.land(Land::default().env("LAND_MOVE_ON_POST", "1"));

    assert!(!out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("moved from"), "{err}");
    assert!(err.contains("Nothing was merged"), "{err}");
    assert!(err.contains("surviving copy"), "{err}");
    assert!(s.put_call().is_none(), "no PUT: {:?}", s.calls());
    assert!(s.closed_pr(), "PR closed: {:?}", s.calls());
    assert!(!s.origin_has("feature"), "remote branch deleted");
    assert_eq!(
        s.git_in_wt(&["rev-parse", "HEAD"]),
        head,
        "local branch kept"
    );
    assert!(!s.hold_marker().exists());
}

#[rstest]
fn a_foreign_commit_on_the_remote_branch_keeps_it_when_abandoning(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    // While wt posts the status, someone pushes to the branch and main moves:
    // the attempt is abandoned, but the lease sees a branch that is no longer
    // the gated head and keeps it.
    let out = s.land(
        Land::default()
            .env("LAND_MOVE_ON_POST", "1")
            .env("LAND_INTRUDE", "1"),
    );

    assert!(!out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("remote branch was kept"), "{err}");
    assert!(
        s.origin_has("feature"),
        "the intruder's commit is not deleted"
    );
    assert!(s.closed_pr(), "PR closed");
    assert!(s.put_call().is_none(), "{:?}", s.calls());
}

#[rstest]
fn a_denied_remote_delete_keeps_the_remote_branch_and_says_so(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    let origin = s.repo.remote_path().unwrap().to_path_buf();
    // A pre-receive hook cannot be used (wt never pushes to it twice), so make
    // the delete itself refuse: origin denies deleting refs.
    s.repo.run_git(&[
        "--git-dir",
        origin.to_str().unwrap(),
        "config",
        "receive.denyDeletes",
        "true",
    ]);

    let out = s.land(Land::default().env("LAND_MOVE_ON_POST", "1"));

    assert!(!out.status.success(), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("remote branch was kept"), "{err}");
    assert!(s.origin_has("feature"), "remote branch kept");
    assert!(s.closed_pr(), "PR closed");
}

// ---- Retry and unclear failures ----

#[rstest]
fn transient_put_errors_retry_and_then_land(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    let out = s.land(Land::default().env("LAND_FAILS", "2"));

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(s.put_calls(), 3, "{:?}", s.calls());
    assert!(stderr(&out).contains("retrying"), "{}", stderr(&out));
}

#[rstest]
fn transient_errors_that_never_clear_stop_after_three_tries_and_abandon(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    let head = s.git_in_wt(&["rev-parse", "HEAD"]);

    let out = s.land(Land::default().env("LAND_FAILS", "99"));

    assert!(!out.status.success());
    assert_eq!(s.put_calls(), 3, "{:?}", s.calls());
    assert!(s.closed_pr(), "PR closed");
    assert!(!s.origin_has("feature"), "remote branch deleted");
    assert_eq!(
        s.git_in_wt(&["rev-parse", "HEAD"]),
        head,
        "local branch kept"
    );
    assert!(
        stderr(&out).contains("Nothing was merged"),
        "{}",
        stderr(&out)
    );
}

#[rstest]
fn a_refusal_that_is_a_decision_is_not_retried(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    let out = s.land(Land::default().env("LAND_FAILS", "99").env(
        "LAND_FAIL_ERR",
        "gh: Pull Request is not mergeable (HTTP 405)",
    ));

    assert!(!out.status.success());
    assert_eq!(s.put_calls(), 1, "{:?}", s.calls());
    assert!(s.closed_pr());
}

#[rstest]
fn a_failed_put_whose_pr_is_merged_continues_from_the_merge_commit(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    let out = s.land(
        Land::default()
            .env("LAND_FAILS", "99")
            .env("LAND_PUBLISH_ON_FAIL", "1")
            .env("LAND_STATE", "merged")
            .env("LAND_FAIL_ERR", "gh: connection reset (HTTP 400)"),
    );

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(
        stderr(&out).contains("is merged; continuing from"),
        "{}",
        stderr(&out)
    );
    assert!(!s.closed_pr(), "a merged PR is not closed");
    assert_eq!(
        s.git(&["log", "--format=%s", "-1", "origin/main"]),
        "commit B"
    );
}

#[rstest]
fn a_retry_after_the_first_put_landed_reads_the_merged_state(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    // The first PUT lands but its answer is lost (502); the second attempt then
    // sees a moved base, stops retrying and asks GitHub whether the PR merged.
    let out = s.land(
        Land::default()
            .env("LAND_FAILS", "1")
            .env("LAND_PUBLISH_ON_FAIL", "1")
            .env("LAND_STATE", "merged"),
    );

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert_eq!(
        s.put_calls(),
        1,
        "no second PUT onto a moved base: {:?}",
        s.calls()
    );
    assert!(!s.closed_pr());
    assert!(!s.hold_marker().exists());
}

#[rstest]
fn a_base_that_moves_between_retries_without_our_commits_is_unknown_not_abandoned(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    // The first PUT fails and the base moves before the retry. The PR reads as
    // unmerged, but the target now holds a commit that is not this landing: the
    // outcome cannot be proven either way, so nothing is closed or deleted.
    let out = s.land(
        Land::default()
            .env("LAND_FAILS", "99")
            .env("LAND_MOVE_AFTER_FIRST_PUT", "1"),
    );

    assert_eq!(out.status.code(), Some(5), "stderr: {}", stderr(&out));
    assert_eq!(
        s.put_calls(),
        1,
        "no retry onto a moved base: {:?}",
        s.calls()
    );
    assert!(!s.closed_pr(), "PR left alone: {:?}", s.calls());
    assert!(s.origin_has("feature"), "branch left alone");
    let marker = std::fs::read_to_string(s.hold_marker()).expect("marker kept");
    assert!(marker.contains("UNKNOWN"), "{marker}");
}

#[rstest]
fn an_unreadable_pr_state_closes_nothing(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    let out = s.land(
        Land::default()
            .env("LAND_FAILS", "99")
            .env("LAND_FAIL_ERR", "gh: Unprocessable (HTTP 422)")
            .env("LAND_STATE", "unreadable"),
    );

    assert_eq!(out.status.code(), Some(5), "stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("UNKNOWN"), "{err}");
    assert!(err.contains("Check the PR on GitHub"), "{err}");
    assert!(!s.closed_pr(), "PR left alone: {:?}", s.calls());
    assert!(s.origin_has("feature"), "branch left alone");
    let marker = std::fs::read_to_string(s.hold_marker()).expect("marker written");
    assert!(
        marker.contains("UNKNOWN") && marker.contains("pr: 18"),
        "{marker}"
    );
}

// ---- Verification ----

#[rstest]
fn a_landing_on_a_different_base_exits_3_with_a_hold_marker(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    let out = s.land(Land::default().env("LAND_MODE", "base-moved"));

    assert_eq!(out.status.code(), Some(3), "stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("HOLD"), "{err}");
    assert!(err.contains("surviving copy"), "{err}");
    let marker = std::fs::read_to_string(s.hold_marker()).expect("hold marker written");
    assert!(marker.contains("pr: 18"), "{marker}");
    assert!(marker.contains("recorded base:"), "{marker}");
    assert!(marker.contains("base: MISMATCH"), "{marker}");
    assert!(s.origin_has("feature"), "the remote branch is kept");
    assert!(
        s.git_in_wt(&["rev-parse", "HEAD"]).len() == 40,
        "local branch kept"
    );
}

#[rstest]
#[case::tree("tree-mismatch", "different tree")]
#[case::message("message-mismatch", "different message")]
#[case::author("author-mismatch", "different author")]
#[case::date("date-mismatch", "different author date")]
fn a_landing_with_different_content_exits_3_and_reports_both_results(
    repo: TestRepo,
    #[case] mode: &str,
    #[case] why: &str,
) {
    let s = landing_scenario(repo, true, &gated());

    let out = s.land(Land::default().env("LAND_MODE", mode));

    assert_eq!(out.status.code(), Some(3), "stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("base: ok"),
        "the base result is reported: {err}"
    );
    assert!(err.contains("content: MISMATCH"), "{err}");
    assert!(err.contains(why), "wanted {why:?} in: {err}");
    assert!(s.hold_marker().exists(), "hold marker written");
    assert!(s.origin_has("feature"), "the remote branch is kept");
}

#[rstest]
fn a_cleanup_failure_after_a_verified_landing_exits_4(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    let origin = s.repo.remote_path().unwrap().to_path_buf();
    s.repo.run_git(&[
        "--git-dir",
        origin.to_str().unwrap(),
        "config",
        "receive.denyDeletes",
        "true",
    ]);

    let out = s.land(Land::default());

    assert_eq!(out.status.code(), Some(4), "stderr: {}", stderr(&out));
    assert!(
        stderr(&out).contains("landed and verified"),
        "{}",
        stderr(&out)
    );
    assert!(!s.hold_marker().exists(), "a verified landing is not held");
    assert_eq!(
        s.git(&["log", "--format=%s", "-1", "origin/main"]),
        "commit B"
    );
}

#[rstest]
fn a_failure_after_the_landing_exits_4_not_1(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    let wt = s.wt.to_str().unwrap().to_string();

    // The landing succeeds; then the worktree is dirtied, so removing it fails.
    let out = s.land(Land::default().args(&["--remove"]).env("LAND_DIRTY", &wt));

    assert_eq!(out.status.code(), Some(4), "stderr: {}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("landed and verified"), "{err}");
    assert!(err.contains("later step failed"), "{err}");
    assert_eq!(
        s.git(&["log", "--format=%s", "-1", "origin/main"]),
        "commit B",
        "the commits are on the target"
    );
}

#[rstest]
fn a_failure_after_the_landing_still_prints_one_json_document(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    let wt = s.wt.to_str().unwrap().to_string();

    let out = s.land(
        Land::default()
            .args(&["--remove", "--format", "json"])
            .env("LAND_DIRTY", &wt),
    );

    assert_eq!(out.status.code(), Some(4), "stderr: {}", stderr(&out));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON document");
    assert_eq!(doc["landing"], "rebase");
    assert_eq!(doc["pr"], 18);
    assert!(doc["error"].as_str().unwrap().contains("later step failed"));
}

#[rstest]
#[case::three("3")]
#[case::four("4")]
#[case::five("5")]
fn a_gate_failing_with_a_reserved_code_exits_1(repo: TestRepo, #[case] code: &str) {
    let s = landing_scenario(repo, true, &gated_config(&format!("exit {code}")));

    let out = s.land(Land::default());

    assert_eq!(out.status.code(), Some(1), "stderr: {}", stderr(&out));
    assert!(s.put_call().is_none());
    assert!(!s.origin_has("feature"));
}

// ---- A gate that changes the worktree ----

#[rstest]
fn a_gate_that_writes_a_file_refuses_before_the_push(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated_config("echo built > gate-output.txt"));

    let out = s.land(Land::default());

    s.assert_nothing_happened(&out, "gate left uncommitted changes");
}

// ---- The pending marker ----

#[rstest]
fn the_marker_is_pending_at_the_put_and_gone_after_a_verified_landing(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    let out = s.land(Land::default().env("LAND_MARKER", s.hold_marker().to_str().unwrap()));

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let seen = std::fs::read_to_string(s.repo.home_path().join("landing-work/marker-seen"))
        .expect("a marker existed when the PUT ran");
    assert!(seen.contains("PENDING"), "{seen}");
    assert!(!s.hold_marker().exists(), "removed once verified");
}

#[rstest]
fn a_marker_created_during_the_gates_stops_the_landing_before_the_put(repo: TestRepo) {
    let s = landing_scenario(
        repo,
        true,
        &gated_config(
            "echo HOLD > \\\"$(git rev-parse --path-format=absolute --git-common-dir)/wt-rebase-landing-hold\\\"",
        ),
    );

    let out = s.land(Land::default());

    assert!(!out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("hold marker"), "{}", stderr(&out));
    assert!(s.put_call().is_none(), "no PUT: {:?}", s.calls());
    assert!(s.closed_pr(), "the attempt is abandoned");
    assert!(
        std::fs::read_to_string(s.hold_marker())
            .unwrap()
            .contains("HOLD"),
        "the other marker is left alone"
    );
}

#[rstest]
fn a_marked_pr_found_when_the_squash_path_opens_it_is_refused(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());

    // The branch is not on origin, so the early check is skipped; the PR the
    // landing path looks up carries the marker.
    let out = s.land(Land {
        pr_list: "Auto-opened.\n\nwt-landing: rebase\n",
        args: vec![],
        ..Land::default()
    });

    assert!(!out.status.success(), "{}", stderr(&out));
    assert!(s.put_call().is_none(), "{:?}", s.calls());
}

#[rstest]
fn the_marker_must_be_a_whole_line(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    s.repo
        .run_git_in(&s.wt, &["push", "-u", "origin", "feature"]);

    let out = s.land(Land {
        pr_list: "Mentions wt-landing: rebase in passing\n",
        args: vec![],
        ..Land::default()
    });

    assert!(
        !stderr(&out).contains("collapse its commits"),
        "{}",
        stderr(&out)
    );
}

// ---- Identity is compared exactly ----

/// Commit `message` with a non-UTC author date and a distinct author.
fn commit_with_identity(s: &Scenario, file: &str, message: &str) {
    std::fs::write(s.wt.join(file), file).unwrap();
    s.repo.run_git_in(&s.wt, &["add", file]);
    let status = std::process::Command::new("git")
        .current_dir(&s.wt)
        .args(["commit", "-q", "--cleanup=verbatim", "-m", message])
        .env("GIT_AUTHOR_NAME", "Zoë Ünïcode")
        .env("GIT_AUTHOR_EMAIL", "zoe@example.com")
        .env("GIT_AUTHOR_DATE", "2020-01-02T03:04:05+0530")
        .env("GIT_COMMITTER_NAME", "Committer")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .status()
        .unwrap();
    assert!(status.success());
}

#[rstest]
fn exact_message_author_and_date_survive_and_verify(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    commit_with_identity(
        &s,
        "u.txt",
        "ünïcode ✓ subject\n\nbody line\n\nSigned-off-by: A <a@example.com>\nCo-authored-by: B <b@example.com>\n\n\n",
    );

    let out = s.land(Land::default().args(&["--expect-commits", "3"]));

    assert!(out.status.success(), "stderr: {}", stderr(&out));
    let landed = s.git(&["log", "-1", "--format=%an|%ad", "--date=raw", "origin/main"]);
    assert_eq!(landed, "Zoë Ünïcode|1577914445 +0530");
}

#[rstest]
fn a_message_that_differs_only_in_trailing_blank_lines_is_a_mismatch(repo: TestRepo) {
    let s = landing_scenario(repo, true, &gated());
    commit_with_identity(&s, "t.txt", "subject\n\n\n");

    let out = s.land(Land::default().env("LAND_MODE", "message-mismatch"));

    assert_eq!(out.status.code(), Some(3), "stderr: {}", stderr(&out));
    assert!(
        stderr(&out).contains("different message"),
        "{}",
        stderr(&out)
    );
}

#[rstest]
fn a_gate_that_commits_refuses_before_the_push(repo: TestRepo) {
    // The tree stays clean, so only the HEAD comparison can see this.
    let s = landing_scenario(
        repo,
        true,
        &gated_config("echo g > g.txt && git add g.txt && git commit -qm gate-commit"),
    );
    let before = s.git_in_wt(&["rev-parse", "HEAD"]);

    let out = s.land(Land::default());

    s.assert_nothing_happened(&out, "moved HEAD");
    assert_ne!(s.git_in_wt(&["rev-parse", "HEAD"]), before);
}
