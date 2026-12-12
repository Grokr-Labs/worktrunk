//! Remote-aware push for `wt merge`.
//!
//! Normal `git push` assumes the remote is either absent or a fast-forwardable
//! subset of the local branch. In agent-only workflows that assumption
//! frequently fails: feature branches are pushed to origin with intermediate
//! commits for CI visibility, PR reviews, and multi-session handoffs, and
//! then `wt merge` locally squashes them. The result is a non-fast-forward
//! push which plain `git push` cannot resolve without `--force`, and
//! force-push is disallowed by convention in governed repos.
//!
//! This module models the four possible remote-state outcomes and dispatches
//! to a configured reconciliation strategy. See
//! [`worktrunk::config::RemoteDivergenceStrategy`]
//! for the user-facing explanation.
//!
//! ## Module placement
//!
//! Lives next to `push.rs` because it is the policy layer around the actual
//! `git push` — a push that knows about GitHub PRs and can fall back to
//! server-side squash or branch restacking instead of force-pushing.

use anyhow::{Context, anyhow};
use worktrunk::config::RemoteDivergenceStrategy;
use worktrunk::git::Repository;
use worktrunk::shell_exec::Cmd;

/// Snapshot of how local HEAD relates to `origin/<branch>`.
///
/// Produced once per reconciliation run by [`classify_remote_state`]; dispatch
/// is a pure match on the variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteState {
    /// `origin/<branch>` does not exist. First push; no reconciliation needed.
    Absent,

    /// `origin/<branch>` points at the same commit as local HEAD. No-op.
    InSync,

    /// Local is strictly ahead of `origin/<branch>` (every remote commit is in
    /// local history; local has more). A plain fast-forward push lands them —
    /// no rebase, no server-side squash of stale content.
    LocalAhead,

    /// Local and remote have genuinely diverged: remote has `behind > 0` commits
    /// not in local AND local has `ahead > 0` commits not in remote. This is the
    /// collision that needs reconciliation (rebase / restack / remote-squash).
    Diverges { behind: u32, ahead: u32 },

    /// Remote is strictly ahead of local (someone pushed while we were
    /// working). Reconcile by rebasing local onto remote, then retry.
    Ahead,
}

/// Classify the remote state of `branch` relative to local HEAD.
///
/// Fetches `origin/<branch>` first so the tracking ref is fresh. Returns
/// [`RemoteState::Absent`] if the remote branch does not exist.
pub fn classify_remote_state(repo: &Repository, branch: &str) -> anyhow::Result<RemoteState> {
    // ls-remote answers "does origin have this branch?" without touching local refs.
    let ls_remote = repo
        .run_command(&["ls-remote", "--heads", "origin", branch])
        .context("failed to query origin for branch state")?;
    if ls_remote.trim().is_empty() {
        return Ok(RemoteState::Absent);
    }

    // Fetch so origin/<branch> is current before comparing.
    repo.run_command(&["fetch", "origin", branch])
        .context("failed to fetch origin/<branch>")?;

    let local_head = repo.run_command(&["rev-parse", "HEAD"])?.trim().to_string();
    let remote_ref = format!("origin/{branch}");
    let remote_head = repo
        .run_command(&["rev-parse", &remote_ref])?
        .trim()
        .to_string();

    if local_head == remote_head {
        return Ok(RemoteState::InSync);
    }

    // `rev-list --count A..B` counts commits reachable from B but not from A.
    let behind = count_commits(repo, &format!("HEAD..{remote_ref}"))?;
    let ahead = count_commits(repo, &format!("{remote_ref}..HEAD"))?;

    if ahead == 0 && behind > 0 {
        Ok(RemoteState::Ahead)
    } else if behind == 0 && ahead > 0 {
        // Clean fast-forward: every remote commit is in local history.
        Ok(RemoteState::LocalAhead)
    } else {
        Ok(RemoteState::Diverges { behind, ahead })
    }
}

fn count_commits(repo: &Repository, range: &str) -> anyhow::Result<u32> {
    let out = repo.run_command(&["rev-list", "--count", range])?;
    out.trim()
        .parse::<u32>()
        .with_context(|| format!("failed to parse commit count for range {range}"))
}

/// Outcome of [`reconcile_and_push`] for the caller to log / report.
///
/// Every variant that includes a `pr_number` means the GitHub side has already
/// squash-merged the feature branch into the target — the local-merge phase in
/// the caller should be skipped and the post-merge sync hook will pull the new
/// target commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// Remote branch didn't exist; pushed it and ran the GitHub squash-merge.
    FirstPush { pr_number: u32 },

    /// Remote already matched local; no push needed, ran GitHub squash-merge.
    AlreadyPushed { pr_number: u32 },

    /// Local was strictly ahead; fast-forward pushed it, ran GitHub squash-merge.
    FastForwardPushed { pr_number: u32 },

    /// Remote was ahead; rebased local onto remote, pushed, ran GitHub
    /// squash-merge.
    RebasedAndPushed { pr_number: u32 },

    /// Diverged remote + `RemoteSquash` strategy: delegated collapse to
    /// GitHub via the REST merge endpoint (no local checkout of target).
    RemoteSquashed { pr_number: u32 },

    /// Diverged remote + `Restack` strategy: created `<branch>-vN`, closed the
    /// old PR as superseded, opened a new PR, squash-merged the new PR.
    Restacked {
        new_branch: String,
        closed_pr: Option<u32>,
        new_pr: u32,
    },

    /// `[merge].draft = true`: pushed and opened a draft PR, but skipped the
    /// auto-merge step because GitHub's merge API rejects drafts (HTTP 405).
    /// The operator marks the PR ready-for-review and re-runs `wt merge` to
    /// land it.
    OpenedDraftPr { pr_number: u32 },
}

/// Reconcile `origin/<branch>` with local HEAD and push.
///
/// * `repo` — the repository to operate on.
/// * `branch` — the feature branch being merged (local current branch).
/// * `target_branch` — the merge target (usually `main`); needed to open a
///   replacement PR when restacking.
/// * `strategy` — what to do when the remote has diverged.
/// * `auto_open_pr_if_missing` — whether to auto-create a PR when the
///   remote-squash path needs one that doesn't exist.
/// * `draft` — when `true` AND we auto-create the PR, open it as a draft and
///   skip the squash-merge step (GitHub rejects merges of drafts with HTTP 405).
///   Returns [`ReconcileOutcome::OpenedDraftPr`] so the caller can prompt the
///   operator to mark the PR ready and re-invoke `wt merge`.
pub fn reconcile_and_push(
    repo: &Repository,
    branch: &str,
    target_branch: &str,
    strategy: RemoteDivergenceStrategy,
    auto_open_pr_if_missing: bool,
    draft: bool,
    squash_message: Option<&str>,
) -> anyhow::Result<ReconcileOutcome> {
    let state = classify_remote_state(repo, branch)?;

    // Handle the diverged paths up front — Restack and Abort don't share the
    // Absent/InSync/LocalAhead/Ahead terminal (they take their own code path).
    if let RemoteState::Diverges { .. } = state {
        match strategy {
            RemoteDivergenceStrategy::Restack => {
                return do_restack(repo, branch, target_branch, auto_open_pr_if_missing, draft);
            }
            RemoteDivergenceStrategy::Abort => {
                return Err(anyhow!(abort_message(branch, target_branch)));
            }
            RemoteDivergenceStrategy::RemoteSquash => {
                // The diverged-but-pushable content IS the open PR's diff, but
                // only when the remote head carries the content wt gated
                // locally. Otherwise the server-side squash would silently
                // drop the unpushed local commits (BRW-3ECXCH).
                if !remote_tree_matches_local(repo, branch)? {
                    let missing = missing_local_commits(repo, branch)?;
                    let behind = match state {
                        RemoteState::Diverges { behind, .. } => behind,
                        _ => 0,
                    };
                    return Err(anyhow!(diverged_content_message(
                        branch,
                        target_branch,
                        &missing,
                        behind
                    )));
                }
                // Equal trees are not enough: GitHub squashes the remote head
                // onto the CURRENT target, and a head based on an older target
                // yields a different tree than the one wt gated. Refuse before
                // the irreversible merge rather than fail verification after it.
                ensure_github_squash_matches_gated(repo, branch, target_branch)?;
                // Skip push — gh squashes the PR's existing commits
                // server-side. A local squash would be force-push territory.
            }
        }
    }

    // Push the feature branch so the PR references all local commits. The
    // RemoteSquash-on-diverged case is the exception handled above.
    match &state {
        RemoteState::Absent => {
            repo.run_command(&["push", "-u", "origin", branch])
                .context("initial push to origin failed")?;
        }
        RemoteState::InSync => { /* remote already matches local */ }
        RemoteState::LocalAhead => {
            // Clean fast-forward — push the extra local commits onto the PR branch.
            repo.run_command(&["push", "origin", branch])
                .context("fast-forward push to origin failed")?;
        }
        RemoteState::Ahead => {
            repo.run_command(&["rebase", &format!("origin/{branch}")])
                .context("rebase onto origin/<branch> failed")?;
            repo.run_command(&["push", "origin", branch])
                .context("push after rebase failed")?;
        }
        RemoteState::Diverges { .. } => { /* RemoteSquash: gh owns the collapse */ }
    }

    // The head sha the GitHub merge is bound to. On the Diverges+RemoteSquash
    // path local HEAD was never pushed, so the verified head is the remote's
    // (equal-tree) head; on every other path HEAD is what origin now holds.
    let gated_head = head_sha(repo)?;
    let expected_head = match state {
        RemoteState::Diverges { .. } => rev_parse(repo, &format!("origin/{branch}"))?,
        _ => gated_head.clone(),
    };

    // Single terminal step shared by every "push-then-merge" outcome.
    match finalize_via_github(
        repo,
        &FinalizeRequest {
            branch,
            target_branch,
            auto_open_pr_if_missing,
            draft,
            squash_message,
            expected_head: &expected_head,
            gated_head: &gated_head,
        },
    )? {
        FinalizeOutcome::Merged(pr_number) => Ok(match state {
            RemoteState::Absent => ReconcileOutcome::FirstPush { pr_number },
            RemoteState::InSync => ReconcileOutcome::AlreadyPushed { pr_number },
            RemoteState::LocalAhead => ReconcileOutcome::FastForwardPushed { pr_number },
            RemoteState::Ahead => ReconcileOutcome::RebasedAndPushed { pr_number },
            RemoteState::Diverges { .. } => ReconcileOutcome::RemoteSquashed { pr_number },
        }),
        FinalizeOutcome::OpenedDraft(pr_number) => {
            Ok(ReconcileOutcome::OpenedDraftPr { pr_number })
        }
    }
}

/// Internal terminal-step outcome bridging [`finalize_via_github`] and
/// [`reconcile_and_push`]: a draft auto-open is a successful no-merge exit, not
/// an error, but it's not the same shape as the merged outcome either.
enum FinalizeOutcome {
    /// PR exists and was squash-merged via the API.
    Merged(u32),
    /// PR was newly auto-created as a draft; merge was skipped intentionally.
    OpenedDraft(u32),
}

/// Inputs to [`finalize_via_github`].
struct FinalizeRequest<'a> {
    branch: &'a str,
    target_branch: &'a str,
    auto_open_pr_if_missing: bool,
    draft: bool,
    squash_message: Option<&'a str>,
    /// Remote head sha wt verified; the GitHub merge is bound to it.
    expected_head: &'a str,
    /// Local HEAD sha wt gated; the merged change must contain exactly its content.
    gated_head: &'a str,
}

/// Open (or find) a PR for `branch` targeting `target_branch`, squash-merge it
/// via GitHub bound to `expected_head`, fetch the new `target_branch` tip,
/// verify the squash commit carries the gated content, delete the remote
/// feature branch, then advance the local target. Shared terminal for every
/// "the feature is now on origin, land it" outcome.
///
/// When `draft` is true AND we auto-create the PR, the PR is opened as a draft
/// and the merge step is skipped — GitHub's merge API refuses drafts with
/// HTTP 405 (BRW-MAM60H). Returns [`FinalizeOutcome::OpenedDraft`] so the caller
/// can stop cleanly and prompt the operator to mark the PR ready.
fn finalize_via_github(
    repo: &Repository,
    req: &FinalizeRequest<'_>,
) -> anyhow::Result<FinalizeOutcome> {
    let branch = req.branch;
    let target_branch = req.target_branch;
    let (pr_number, just_opened_draft) = match find_open_pr(repo, branch)? {
        Some(n) => (n, false),
        None if req.auto_open_pr_if_missing => (
            open_pr(repo, branch, target_branch, req.draft, req.squash_message)?,
            req.draft,
        ),
        None => {
            return Err(anyhow!(
                "wt merge expected an open PR for branch '{branch}' targeting '{target_branch}', \
and `auto_open_pr_if_missing` is disabled. Either open one manually \
(`gh pr create --head {branch} --base {target_branch}`) or set \
`[merge] auto_open_pr_if_missing = true` in wt config."
            ));
        }
    };

    if just_opened_draft {
        // Draft PRs can't be merged via the API (HTTP 405). Stop cleanly and
        // let the operator mark the PR ready, then re-invoke `wt merge`.
        return Ok(FinalizeOutcome::OpenedDraft(pr_number));
    }

    land_pr(
        repo,
        &LandRequest {
            pr_number,
            branch,
            target_branch,
            expected_head: req.expected_head,
            gated_head: req.gated_head,
            squash_message: req.squash_message,
            merge_failure: "squash-merge via GitHub REST API failed",
        },
    )?;
    Ok(FinalizeOutcome::Merged(pr_number))
}

/// Inputs to [`land_pr`].
struct LandRequest<'a> {
    pr_number: u32,
    branch: &'a str,
    target_branch: &'a str,
    expected_head: &'a str,
    gated_head: &'a str,
    squash_message: Option<&'a str>,
    /// Context attached to a failed merge PUT.
    merge_failure: &'static str,
}

/// Squash-merge a PR bound to `expected_head`, then verify before cleaning up.
///
/// Order matters: PUT, fetch the target, verify the squash commit against
/// `gated_head`, delete the remote branch, advance the local target. On a failed
/// verification wt does not delete the remote branch (GitHub may already have,
/// if the repository auto-deletes head branches), and the caller's `?` keeps the
/// local worktree and branch.
fn land_pr(repo: &Repository, req: &LandRequest<'_>) -> anyhow::Result<()> {
    let squash_sha =
        squash_merge_pr_via_api(repo, req.pr_number, req.expected_head, req.squash_message)
            .context(req.merge_failure)?;

    repo.run_command(&["fetch", "origin", req.target_branch])
        .with_context(|| {
            format!(
                "PR #{} merged as {squash_sha} but fetching origin/{} to verify it failed",
                req.pr_number, req.target_branch
            )
        })?;
    verify_squash_commit(repo, &squash_sha, req.gated_head).with_context(|| {
        format!(
            "PR #{} was squash-merged but the merge failed verification; wt did not delete the \
remote branch '{}' (GitHub may have, if auto-delete is on) and did not remove the local worktree",
            req.pr_number, req.branch
        )
    })?;

    delete_remote_branch(repo, req.branch)?;
    advance_target_branch(repo, req.target_branch)
}

/// Advance the local `target_branch` ref to `origin/<target_branch>`,
/// syncing the worktree that holds it.
///
/// `git reset --keep` must run IN the target's worktree: the reset moves the
/// branch ref AND updates the index AND syncs the working tree in one
/// HEAD-from-OLD-to-NEW transition. Splitting "move ref" from "sync worktree"
/// (e.g. `update-ref` followed by `reset --keep` from the same worktree) makes
/// the reset a no-op for working-tree updates because HEAD already equals the
/// target by the time it runs.
///
/// `--keep` aborts on uncommitted modifications to tracked files rather than
/// discarding them. The fallback `update-ref` runs only when no worktree holds
/// the branch (rare; bare repos with no default-branch worktree).
fn advance_target_branch(repo: &Repository, target_branch: &str) -> anyhow::Result<()> {
    repo.run_command(&["fetch", "origin", target_branch])?;
    let new_ref = format!("refs/remotes/origin/{target_branch}");

    if let Some(target_path) = repo.worktree_for_branch(target_branch)? {
        repo.worktree_at(&target_path)
            .run_command(&["reset", "--keep", &new_ref])
            .with_context(|| {
                format!(
                    "failed to advance {target_branch} worktree at {} to origin/{target_branch}; \
                     if it has local modifications to tracked files, stash or commit them \
                     and run `git reset --keep origin/{target_branch}` manually",
                    target_path.display(),
                )
            })?;
    } else {
        repo.run_command(&[
            "update-ref",
            &format!("refs/heads/{target_branch}"),
            &new_ref,
        ])
        .with_context(|| {
            format!("failed to advance local {target_branch} to origin/{target_branch}")
        })?;
    }
    Ok(())
}

/// Squash-merge an open PR via a `gh api` REST call and return the squash
/// commit sha. Replaces `gh pr merge --squash --delete-branch`, which internally
/// does a local checkout of the target branch — that checkout fails when a
/// sibling worktree (typical in agent-only multi-worktree setups) already
/// holds the target. REST calls are worktree-independent.
///
/// The merge is bound to `expected_head`: GitHub refuses with HTTP 409 when the
/// PR head is no longer that sha, so a push race cannot merge other content.
///
/// `gh api` substitutes `:owner` / `:repo` from the repo's primary remote.
fn squash_merge_pr_via_api(
    repo: &Repository,
    pr_number: u32,
    expected_head: &str,
    squash_message: Option<&str>,
) -> anyhow::Result<String> {
    let args = squash_merge_api_args(pr_number, expected_head, squash_message);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = match gh(repo, &arg_refs) {
        Ok(out) => out,
        Err(e) => {
            if gh_http_status(&e) == Some(409) {
                return Err(e.context(format!(
                    "PR #{pr_number} head moved since wt verified {expected_head}; \
nothing was merged. Re-run `wt merge`"
                )));
            }
            return Err(e.context("squash-merge PUT returned non-success"));
        }
    };
    let squash_sha = out.trim();
    if !is_hex_sha(squash_sha) {
        return Err(anyhow!(
            "PR #{pr_number} may have been merged but gh returned no squash commit sha \
(got {squash_sha:?}); check the PR on GitHub before re-running"
        ));
    }
    Ok(squash_sha.to_string())
}

/// Arguments for `PUT /repos/{owner}/{repo}/pulls/{n}/merge` with
/// `merge_method=squash`, bound to `expected_head` via the `sha` parameter and
/// printing only the squash commit sha (`--jq .sha`).
///
/// When `squash_message` is provided (the locally generated squash message —
/// see push_to_origin in `wt merge`), it is passed as commit_title +
/// commit_message so the squash commit carries it even on re-merges where the
/// PR title is stale. Otherwise GitHub falls back to the PR title + body.
fn squash_merge_api_args(
    pr_number: u32,
    expected_head: &str,
    squash_message: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "api".into(),
        "-X".into(),
        "PUT".into(),
        pr_merge_api_path(pr_number),
        "-f".into(),
        "merge_method=squash".into(),
        "-f".into(),
        format!("sha={expected_head}"),
    ];
    if let Some(msg) = squash_message {
        let (title, body) = msg.split_once('\n').unwrap_or((msg, ""));
        args.push("-f".into());
        args.push(format!("commit_title={}", title.trim()));
        args.push("-f".into());
        args.push(format!("commit_message={}", body.trim_start()));
    }
    args.push("--jq".into());
    args.push(".sha".into());
    args
}

fn is_hex_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// DELETE the remote feature branch. Tolerates the branch already being gone
/// (e.g., the squash-merge already deleted it via the repo's auto-delete setting).
fn delete_remote_branch(repo: &Repository, branch: &str) -> anyhow::Result<()> {
    match gh(repo, &["api", "-X", "DELETE", &branch_ref_api_path(branch)]) {
        Ok(_) => Ok(()),
        Err(e) if is_ref_already_gone(&e) => Ok(()),
        Err(e) => Err(e.context("delete remote branch via gh api failed")),
    }
}

/// Whether a failed ref DELETE means the branch no longer exists. Inspects only
/// gh's stderr: the argv and branch name (`fix/brw-422abc`) can contain `422`.
fn is_ref_already_gone(e: &anyhow::Error) -> bool {
    gh_http_status(e) == Some(422)
        || e.downcast_ref::<GhError>()
            .is_some_and(|g| g.stderr.contains("Reference does not exist"))
}

/// HTTP status gh reported for a failed `gh api` call, if any. gh ends the
/// message with `(HTTP <status>)`; a bare `409` elsewhere (PR number, repo
/// name, URL) or a status-less failure such as a read timeout is not a status.
fn gh_http_status(e: &anyhow::Error) -> Option<u16> {
    let stderr = &e.downcast_ref::<GhError>()?.stderr;
    stderr
        .rmatch_indices("(HTTP ")
        .filter_map(|(at, marker)| {
            let digits: String = stderr[at + marker.len()..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            let closed = stderr[at + marker.len() + digits.len()..].starts_with(')');
            closed.then(|| digits.parse().ok()).flatten()
        })
        .next()
}

/// Check that the squash commit carries exactly the gated change.
///
/// GitHub's squash of the PR onto its base is the three-way merge of the PR head
/// into the base tip, so `merge-tree(squash^1, gated_head)` is the tree the
/// squash must have. It cannot equal the squash tree if gated content was
/// dropped, and it absorbs a target that moved between gating and merge.
fn verify_squash_commit(
    repo: &Repository,
    squash_sha: &str,
    gated_head: &str,
) -> anyhow::Result<()> {
    let parent = rev_parse(repo, &format!("{squash_sha}^1")).with_context(|| {
        format!("squash commit {squash_sha} is not present after fetching the target")
    })?;
    let actual = rev_parse(repo, &format!("{squash_sha}^{{tree}}"))?;

    let expected = merge_tree(repo, &parent, gated_head).with_context(|| {
        format!(
            "squash commit {squash_sha} cannot be verified: gated head {gated_head} does \
not merge cleanly onto its parent {parent}"
        )
    })?;
    if expected == actual {
        return Ok(());
    }

    let changed = repo
        .run_command(&["diff", "--name-status", &expected, &actual])
        .unwrap_or_default();
    Err(anyhow!(
        "squash commit {squash_sha} does not match the gated content.\n\
  parent:     {parent}\n\
  gated head: {gated_head}\n\
  expected tree {expected}, squash tree {actual}\n\
Files that differ (expected -> squash):\n{}",
        changed.trim_end()
    ))
}

/// GitHub REST API path for squash-merging a PR via `gh api`. `:owner` / `:repo`
/// are gh placeholders resolved from the current repo's primary remote.
fn pr_merge_api_path(pr_number: u32) -> String {
    format!("repos/:owner/:repo/pulls/{pr_number}/merge")
}

/// GitHub REST API path for the git ref of a remote branch.
fn branch_ref_api_path(branch: &str) -> String {
    format!("repos/:owner/:repo/git/refs/heads/{branch}")
}

/// Canonical pwm-os recovery pattern: create a fresh `<branch>-vN` from the
/// local squash, push it, close the old PR as superseded, open a new PR, and
/// finalize the cycle by squash-merging the new PR. The `_auto_open_pr_if_missing`
/// argument is accepted for signature parity with the terminal step; restack
/// always opens its replacement PR explicitly.
///
/// When `draft` is true the replacement PR is opened as a draft and the merge
/// step is skipped (drafts return HTTP 405 from the merge API, BRW-MAM60H);
/// returns [`ReconcileOutcome::OpenedDraftPr`] so the caller stops cleanly.
fn do_restack(
    repo: &Repository,
    branch: &str,
    target_branch: &str,
    _auto_open_pr_if_missing: bool,
    draft: bool,
) -> anyhow::Result<ReconcileOutcome> {
    let new_branch = next_vn_name(repo, branch)?;

    repo.run_command(&["branch", &new_branch, "HEAD"])
        .context("failed to create -vN branch")?;
    repo.run_command(&["push", "-u", "origin", &new_branch])
        .context("failed to push -vN branch")?;

    let closed_pr = find_open_pr(repo, branch)?;
    if let Some(old) = closed_pr {
        let comment = format!(
            "Superseded by replacement branch after wt merge local-squash / remote-history \
collision. Tree unchanged; recreated on `{new_branch}` with a single squash commit."
        );
        gh(
            repo,
            &["pr", "close", &old.to_string(), "--comment", &comment],
        )
        .context("failed to close superseded PR")?;
    }

    let title = commit_subject(repo, "HEAD")?;
    let body = supersession_body(branch, closed_pr);
    let mut create_args = vec!["pr", "create"];
    if draft {
        create_args.push("--draft");
    }
    create_args.extend_from_slice(&[
        "--base",
        target_branch,
        "--head",
        &new_branch,
        "--title",
        &title,
        "--body",
        &body,
    ]);
    let pr_url = gh(repo, &create_args).context("failed to create replacement PR")?;

    let new_pr = parse_pr_number_from_url(&pr_url)
        .with_context(|| format!("failed to parse PR number from gh output: {pr_url:?}"))?;

    if draft {
        // Drafts can't be merged via the API. Stop cleanly; operator marks the
        // replacement PR ready and re-runs `wt merge`. Supersession comment on
        // the closed PR is the audit trail for the restack itself.
        return Ok(ReconcileOutcome::OpenedDraftPr { pr_number: new_pr });
    }

    // Squash-merge the replacement PR and fetch the new target so `wt merge`
    // completes the full cycle rather than leaving a PR open for human
    // attention. Uses the REST API to avoid the local-checkout-of-target
    // failure `gh pr merge` hits in multi-worktree setups.
    let head = head_sha(repo)?;
    land_pr(
        repo,
        &LandRequest {
            pr_number: new_pr,
            branch: &new_branch,
            target_branch,
            expected_head: &head,
            gated_head: &head,
            squash_message: None,
            merge_failure: "failed to squash-merge replacement PR",
        },
    )?;

    Ok(ReconcileOutcome::Restacked {
        new_branch,
        closed_pr,
        new_pr,
    })
}

/// Tree of the clean three-way merge of `theirs` into `ours`.
fn merge_tree(repo: &Repository, ours: &str, theirs: &str) -> anyhow::Result<String> {
    Ok(repo
        .run_command(&["merge-tree", "--write-tree", ours, theirs])?
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string())
}

/// Refuse unless GitHub's squash of `origin/<branch>` would produce the tree wt
/// gated, so an irreversible merge never outruns verification.
///
/// GitHub squashes the PR head onto the CURRENT `origin/<target>`:
/// `merge-tree(origin/<target>, origin/<branch>)`. wt gated
/// `merge-tree(origin/<target>, HEAD)`. They differ when the remote head has
/// the gated tree but is based on an older target than HEAD (a local squash made
/// after the target advanced): the server-side squash would revert the target's
/// newer changes and verification would fail every time, after the merge.
fn ensure_github_squash_matches_gated(
    repo: &Repository,
    branch: &str,
    target_branch: &str,
) -> anyhow::Result<()> {
    repo.run_command(&["fetch", "origin", target_branch])
        .with_context(|| format!("failed to fetch origin/{target_branch}"))?;
    let target_ref = format!("origin/{target_branch}");
    let remote_ref = format!("origin/{branch}");
    let predicted = |theirs: &str| {
        merge_tree(repo, &target_ref, theirs).map_err(|e| {
            anyhow!(unpredictable_squash_message(
                branch,
                target_branch,
                theirs,
                &format!("{e:#}")
            ))
        })
    };
    let github = predicted(&remote_ref)?;
    let gated = predicted("HEAD")?;
    if github == gated {
        return Ok(());
    }
    Err(anyhow!(
        "refusing to squash-merge: GitHub would squash {remote_ref} onto the current \
{target_ref} into tree {github}, not the tree {gated} wt gated from local HEAD. {remote_ref} is \
based on an older {target_branch}, so the merge would not land the gated content.\n\
Nothing was pushed or merged. {}",
        restack_recovery(branch, target_branch)
    ))
}

fn unpredictable_squash_message(
    branch: &str,
    target_branch: &str,
    theirs: &str,
    reason: &str,
) -> String {
    format!(
        "refusing to squash-merge: cannot predict GitHub's squash of {theirs} onto \
origin/{target_branch} ({reason}). Nothing was pushed or merged. {}",
        restack_recovery(branch, target_branch)
    )
}

/// Recovery steps shared by every remote-squash refusal.
fn restack_recovery(branch: &str, target_branch: &str) -> String {
    format!(
        "To land the local content:\n\
  set `[merge] on_diverged_remote = \"restack\"` (wt creates {branch}-vN from HEAD, pushes it and \
merges a replacement PR), or by hand:\n\
  git branch {branch}-v2 HEAD\n\
  git push -u origin {branch}-v2\n\
  gh pr close <old-pr-number> --comment 'Superseded by {branch}-v2'\n\
  gh pr create --base {target_branch} --head {branch}-v2 --title ... --body ..."
    )
}

/// Maximum number of unpushed commits listed in the refusal message.
const MAX_LISTED_COMMITS: usize = 20;

fn rev_parse(repo: &Repository, rev: &str) -> anyhow::Result<String> {
    Ok(repo
        .run_command(&["rev-parse", "--verify", rev])
        .with_context(|| format!("failed to resolve {rev}"))?
        .trim()
        .to_string())
}

fn head_sha(repo: &Repository) -> anyhow::Result<String> {
    rev_parse(repo, "HEAD")
}

/// Whether `origin/<branch>` carries the same tree as local HEAD.
///
/// The only safe reason to squash-merge a diverged remote head: a local
/// squash/rebase of the same content (BRW-3ECXCH).
fn remote_tree_matches_local(repo: &Repository, branch: &str) -> anyhow::Result<bool> {
    let local = rev_parse(repo, "HEAD^{tree}")?;
    let remote = rev_parse(repo, &format!("origin/{branch}^{{tree}}"))?;
    Ok(local == remote)
}

/// Local commits (short sha, subject) reachable from HEAD but not `origin/<branch>`.
fn missing_local_commits(repo: &Repository, branch: &str) -> anyhow::Result<Vec<(String, String)>> {
    let out = repo
        .run_command(&["log", "--format=%h %s", &format!("origin/{branch}..HEAD")])
        .context("failed to list local commits missing from origin")?;
    Ok(out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| match l.split_once(' ') {
            Some((sha, subject)) => (sha.to_string(), subject.to_string()),
            None => (l.to_string(), String::new()),
        })
        .collect())
}

/// Refusal for a diverged remote whose tree differs from local HEAD.
fn diverged_content_message(
    branch: &str,
    target_branch: &str,
    missing: &[(String, String)],
    remote_only: u32,
) -> String {
    let mut listed = String::new();
    for (sha, subject) in missing.iter().take(MAX_LISTED_COMMITS) {
        listed.push_str(&format!("  {sha} {subject}\n"));
    }
    if missing.len() > MAX_LISTED_COMMITS {
        listed.push_str(&format!(
            "  (+{} more)\n",
            missing.len() - MAX_LISTED_COMMITS
        ));
    }
    let remote_note = if remote_only > 0 {
        format!("origin/{branch} also has {remote_only} commit(s) not in local HEAD.\n")
    } else {
        String::new()
    };
    format!(
        "refusing to squash-merge: origin/{branch} does not contain the content wt gated locally, \
so merging the PR's remote head would silently drop {} local commit(s):\n{listed}{remote_note}\
Nothing was pushed or merged. {}",
        missing.len(),
        restack_recovery(branch, target_branch)
    )
}

fn abort_message(branch: &str, target_branch: &str) -> String {
    format!(
        "remote branch 'origin/{branch}' has commits not in the local squash; merge aborted. \
To recover manually:\n\
  git branch {branch}-v2 HEAD\n\
  git push -u origin {branch}-v2\n\
  gh pr close <old-pr-number> --comment 'Superseded by {branch}-v2'\n\
  gh pr create --base {target_branch} --head {branch}-v2 --title ... --body ...\n\
Or re-run with `[merge] on_diverged_remote = \"remote-squash\"` or `\"restack\"`."
    )
}

fn find_open_pr(repo: &Repository, branch: &str) -> anyhow::Result<Option<u32>> {
    let out = gh(
        repo,
        &[
            "pr",
            "list",
            "--head",
            branch,
            "--state",
            "open",
            "--json",
            "number",
            "--jq",
            ".[0].number",
        ],
    )?;
    let trimmed = out.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        trimmed
            .parse::<u32>()
            .map(Some)
            .with_context(|| format!("failed to parse PR number: {trimmed:?}"))
    }
}

/// Open a PR for `branch` targeting `target_branch`. When `draft` is true the
/// PR is created in draft state; otherwise it's opened ready-for-review so the
/// caller's immediate squash-merge step succeeds (BRW-MAM60H — drafts return
/// HTTP 405 from the merge API).
fn open_pr(
    repo: &Repository,
    branch: &str,
    target_branch: &str,
    draft: bool,
    squash_message: Option<&str>,
) -> anyhow::Result<u32> {
    // Prefer the locally generated squash message (subject + body) when present;
    // it's what the server-side squash will use as the commit message. Fall back
    // to the HEAD subject + a generic body otherwise.
    let default_body = format!(
        "Auto-opened by `wt merge` for remote-squash reconciliation. Feature branch `{branch}` \
will be collapsed into one commit on `{target_branch}` by the server-side squash-merge."
    );
    let (title, body) = match squash_message {
        Some(msg) => {
            let (subject, rest) = msg.split_once('\n').unwrap_or((msg, ""));
            (subject.trim().to_string(), rest.trim_start().to_string())
        }
        None => (commit_subject(repo, "HEAD")?, default_body),
    };
    let mut args = vec!["pr", "create"];
    if draft {
        args.push("--draft");
    }
    args.extend_from_slice(&[
        "--base",
        target_branch,
        "--head",
        branch,
        "--title",
        &title,
        "--body",
        &body,
    ]);
    let out = gh(repo, &args)?;
    parse_pr_number_from_url(&out)
        .with_context(|| format!("failed to parse PR number from gh output: {out:?}"))
}

fn next_vn_name(repo: &Repository, branch: &str) -> anyhow::Result<String> {
    // Start at v2; if -v2 already exists locally or remotely, go v3, v4, ...
    // The branch is pushed to origin as part of restack, so we check both.
    let mut n = 2u32;
    loop {
        let candidate = format!("{branch}-v{n}");
        let local_exists = repo
            .run_command_check(&[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{candidate}"),
            ])
            .unwrap_or(false);
        let remote_exists = !repo
            .run_command(&["ls-remote", "--heads", "origin", &candidate])
            .unwrap_or_default()
            .trim()
            .is_empty();
        if !local_exists && !remote_exists {
            return Ok(candidate);
        }
        n += 1;
        if n > 99 {
            return Err(anyhow!(
                "exhausted -v2..-v99 candidates for branch '{branch}'; clean up old restacks"
            ));
        }
    }
}

fn commit_subject(repo: &Repository, commit: &str) -> anyhow::Result<String> {
    Ok(repo
        .run_command(&["log", "-1", "--format=%s", commit])?
        .trim()
        .to_string())
}

fn supersession_body(original_branch: &str, closed_pr: Option<u32>) -> String {
    let super_note = match closed_pr {
        Some(n) => format!("Supersedes #{n}."),
        None => "No prior PR found; this PR replaces the local-squash attempt.".to_string(),
    };
    format!(
        "{super_note}\n\nOriginal branch: `{original_branch}`. Tree unchanged; squashed into a \
single commit for clean main history. Opened automatically by `wt merge` after detecting a \
non-fast-forward remote state."
    )
}

fn parse_pr_number_from_url(url_or_number: &str) -> Option<u32> {
    let trimmed = url_or_number.trim();
    if let Ok(n) = trimmed.parse::<u32>() {
        return Some(n);
    }
    // gh pr create emits the full URL, e.g. https://github.com/owner/repo/pull/704
    trimmed
        .rsplit('/')
        .find_map(|segment| segment.parse::<u32>().ok())
}

/// Invoke `gh` with `args`, returning stdout. Routes through `shell_exec::Cmd`
/// so the invocation participates in the usual worktrunk logging + concurrency
/// semaphore (`gh` is not part of git and doesn't go through `repo.run_command`).
fn gh(repo: &Repository, args: &[&str]) -> anyhow::Result<String> {
    let cwd = repo.current_worktree().root()?;
    let output = Cmd::new("gh")
        .args(args.iter().map(|s| (*s).to_string()))
        .current_dir(cwd)
        .external("remote-reconcile:gh")
        .run()
        .context("failed to spawn gh; is the GitHub CLI installed?")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GhError {
            args: format!("{args:?}"),
            stderr: stderr.trim().to_string(),
        }
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// A failed `gh` invocation. Typed so callers can inspect stderr (never the
/// argument list, which may contain hex that looks like an HTTP status).
#[derive(Debug)]
struct GhError {
    args: String,
    stderr: String,
}

impl std::fmt::Display for GhError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "gh {} failed: {}", self.args, self.stderr)
    }
}

impl std::error::Error for GhError {}

#[cfg(test)]
mod tests {
    use super::*;
    use worktrunk::testing::TestRepo;

    /// Repo + bare origin + a `feature` worktree with one commit, pushed to origin.
    fn pushed_feature() -> (TestRepo, std::path::PathBuf) {
        let mut t = TestRepo::standard();
        t.setup_remote("main");
        let wt = t.add_worktree_with_commit("feature", "f.txt", "v1", "commit A");
        t.run_git_in(&wt, &["push", "-u", "origin", "feature"]);
        (t, wt)
    }

    #[test]
    fn classify_absent_when_branch_never_pushed() {
        let mut t = TestRepo::standard();
        t.setup_remote("main");
        let wt = t.add_worktree_with_commit("feature", "f.txt", "v1", "commit A");
        let repo = Repository::at(&wt).unwrap();
        assert_eq!(
            classify_remote_state(&repo, "feature").unwrap(),
            RemoteState::Absent
        );
    }

    #[test]
    fn classify_in_sync_when_pushed_and_unchanged() {
        let (_t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        assert_eq!(
            classify_remote_state(&repo, "feature").unwrap(),
            RemoteState::InSync
        );
    }

    #[test]
    fn classify_local_ahead_on_clean_fast_forward() {
        // The case the old code mis-reported as Diverges{behind:0,..} and then
        // remote-squashed (dropping the new commit). Must now be LocalAhead.
        let (t, wt) = pushed_feature();
        std::fs::write(wt.join("f.txt"), "v2").unwrap();
        t.run_git_in(&wt, &["add", "f.txt"]);
        t.run_git_in(&wt, &["commit", "-m", "commit B (unpushed)"]);
        let repo = Repository::at(&wt).unwrap();
        assert_eq!(
            classify_remote_state(&repo, "feature").unwrap(),
            RemoteState::LocalAhead
        );
    }

    #[test]
    fn classify_ahead_when_remote_advanced_and_local_behind() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        // Advance origin/feature, then reset local back so it's strictly behind.
        let local_a = repo.run_command(&["rev-parse", "HEAD"]).unwrap();
        let local_a = local_a.trim();
        std::fs::write(wt.join("f.txt"), "remote-v2").unwrap();
        t.run_git_in(&wt, &["add", "f.txt"]);
        t.run_git_in(&wt, &["commit", "-m", "remote commit"]);
        t.run_git_in(&wt, &["push", "origin", "feature"]);
        t.run_git_in(&wt, &["reset", "--hard", local_a]); // local strictly behind
        assert_eq!(
            classify_remote_state(&repo, "feature").unwrap(),
            RemoteState::Ahead
        );
    }

    #[test]
    fn classify_diverges_when_both_sides_have_unique_commits() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let local_a = repo.run_command(&["rev-parse", "HEAD"]).unwrap();
        let local_a = local_a.trim();
        // Push a remote-only commit.
        std::fs::write(wt.join("f.txt"), "remote-v2").unwrap();
        t.run_git_in(&wt, &["add", "f.txt"]);
        t.run_git_in(&wt, &["commit", "-m", "remote commit"]);
        t.run_git_in(&wt, &["push", "origin", "feature"]);
        // Reset local back and make a DIFFERENT local-only commit.
        t.run_git_in(&wt, &["reset", "--hard", local_a]);
        std::fs::write(wt.join("g.txt"), "local-only").unwrap();
        t.run_git_in(&wt, &["add", "g.txt"]);
        t.run_git_in(&wt, &["commit", "-m", "local commit"]);
        assert!(matches!(
            classify_remote_state(&repo, "feature").unwrap(),
            RemoteState::Diverges { behind, ahead } if behind > 0 && ahead > 0
        ));
    }

    #[test]
    fn parse_pr_number_from_numeric_input() {
        assert_eq!(parse_pr_number_from_url("704"), Some(704));
    }

    #[test]
    fn parse_pr_number_from_full_url() {
        assert_eq!(
            parse_pr_number_from_url("https://github.com/Grokr-Labs/pwm-os/pull/704"),
            Some(704)
        );
    }

    #[test]
    fn parse_pr_number_tolerates_trailing_newline() {
        assert_eq!(
            parse_pr_number_from_url("https://github.com/Grokr-Labs/pwm-os/pull/709\n"),
            Some(709)
        );
    }

    #[test]
    fn parse_pr_number_returns_none_for_non_numeric() {
        assert_eq!(parse_pr_number_from_url("not-a-url"), None);
    }

    #[test]
    fn supersession_body_with_prior_pr_references_number() {
        let body = supersession_body("feat/x", Some(709));
        assert!(body.contains("Supersedes #709"));
        assert!(body.contains("feat/x"));
    }

    #[test]
    fn supersession_body_without_prior_pr_notes_absence() {
        let body = supersession_body("feat/x", None);
        assert!(body.contains("No prior PR found"));
    }

    #[test]
    fn abort_message_names_branches_and_fallback_strategies() {
        let msg = abort_message("feat/x", "main");
        assert!(msg.contains("feat/x"));
        assert!(msg.contains("main"));
        assert!(msg.contains("remote-squash"));
        assert!(msg.contains("restack"));
    }

    #[test]
    fn pr_merge_api_path_uses_gh_owner_repo_placeholders() {
        assert_eq!(pr_merge_api_path(722), "repos/:owner/:repo/pulls/722/merge");
    }

    #[test]
    fn branch_ref_api_path_escapes_nothing_and_keeps_slashes() {
        assert_eq!(
            branch_ref_api_path("feat/some-branch"),
            "repos/:owner/:repo/git/refs/heads/feat/some-branch"
        );
    }

    #[test]
    fn branch_ref_api_path_handles_plain_branch_name() {
        assert_eq!(
            branch_ref_api_path("main"),
            "repos/:owner/:repo/git/refs/heads/main"
        );
    }

    // ---- BRW-3ECXCH: never squash-merge a remote head that lacks gated content ----

    fn git_in_wt(t: &TestRepo, wt: &std::path::Path, args: &[&str]) -> String {
        let mut full = vec!["-C", wt.to_str().unwrap()];
        full.extend_from_slice(args);
        t.git_output(&full)
    }

    /// Recreate `feature` the way the incident did: reset to main, redo commit A
    /// under a new sha, then add commits B and C that origin never saw.
    fn recreate_with_unpushed_commits(t: &TestRepo, wt: &std::path::Path) {
        t.run_git_in(wt, &["reset", "--hard", "main"]);
        t.commit_in_worktree(wt, "f.txt", "v1", "commit A recreated");
        t.commit_in_worktree(wt, "b.txt", "b", "commit B unpushed");
        t.commit_in_worktree(wt, "c.txt", "c", "commit C unpushed");
    }

    #[test]
    fn incident_diverged_content_refused_before_gh() {
        let (t, wt) = pushed_feature();
        recreate_with_unpushed_commits(&t, &wt);
        let repo = Repository::at(&wt).unwrap();
        assert!(matches!(
            classify_remote_state(&repo, "feature").unwrap(),
            RemoteState::Diverges { .. }
        ));
        let origin_before = git_in_wt(&t, &wt, &["rev-parse", "origin/feature"]);

        let err = reconcile_and_push(
            &repo,
            "feature",
            "main",
            RemoteDivergenceStrategy::RemoteSquash,
            false,
            false,
            None,
        )
        .unwrap_err()
        .to_string();

        // Pure-git refusal: had it reached gh, the error would be about gh.
        assert!(err.starts_with("refusing to squash-merge"), "got: {err}");
        for subject in [
            "commit B unpushed",
            "commit C unpushed",
            "commit A recreated",
        ] {
            assert!(err.contains(subject), "missing {subject}: {err}");
        }
        let head_b = git_in_wt(&t, &wt, &["rev-parse", "--short", "HEAD~1"]);
        assert!(err.contains(&head_b), "missing short sha {head_b}: {err}");
        assert!(
            err.contains("restack") && err.contains("feature-v2"),
            "got: {err}"
        );
        assert_eq!(
            git_in_wt(&t, &wt, &["ls-remote", "origin", "feature"])
                .split_whitespace()
                .next()
                .unwrap(),
            origin_before,
            "refusal must not push"
        );
    }

    #[test]
    fn remote_tree_matches_local_true_after_local_squash() {
        let (t, wt) = pushed_feature();
        t.commit_in_worktree(&wt, "g.txt", "g", "commit B");
        t.run_git_in(&wt, &["push", "origin", "feature"]);
        t.run_git_in(&wt, &["reset", "--soft", "main"]);
        t.run_git_in(&wt, &["commit", "-m", "squashed A+B"]);
        let repo = Repository::at(&wt).unwrap();
        assert!(matches!(
            classify_remote_state(&repo, "feature").unwrap(),
            RemoteState::Diverges { .. }
        ));
        assert!(remote_tree_matches_local(&repo, "feature").unwrap());
    }

    #[test]
    fn remote_tree_matches_local_false_when_content_added() {
        let (t, wt) = pushed_feature();
        t.commit_in_worktree(&wt, "g.txt", "g", "commit B");
        let repo = Repository::at(&wt).unwrap();
        classify_remote_state(&repo, "feature").unwrap();
        assert!(!remote_tree_matches_local(&repo, "feature").unwrap());
    }

    #[test]
    fn missing_local_commits_lists_only_unpushed() {
        let (t, wt) = pushed_feature();
        t.commit_in_worktree(&wt, "g.txt", "g", "commit B");
        t.commit_in_worktree(&wt, "h.txt", "h", "commit C");
        let repo = Repository::at(&wt).unwrap();
        classify_remote_state(&repo, "feature").unwrap();
        let missing = missing_local_commits(&repo, "feature").unwrap();
        let subjects: Vec<&str> = missing.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(subjects, vec!["commit C", "commit B"]);
        assert!(missing.iter().all(|(sha, _)| sha.len() >= 7));
    }

    #[test]
    fn diverged_content_message_lists_commits_and_recovery() {
        let missing = vec![
            ("abc1234".to_string(), "add widget".to_string()),
            ("def5678".to_string(), "fix widget".to_string()),
        ];
        let msg = diverged_content_message("feat/x", "main", &missing, 1);
        assert!(msg.contains("drop 2 local commit(s)"));
        assert!(msg.contains("  abc1234 add widget\n  def5678 fix widget\n"));
        assert!(msg.contains("origin/feat/x also has 1 commit(s)"));
        assert!(msg.contains("on_diverged_remote = \"restack\""));
        assert!(msg.contains("git branch feat/x-v2 HEAD"));
        assert!(msg.contains("--base main --head feat/x-v2"));
        assert!(!msg.contains("more)"));
    }

    #[test]
    fn diverged_content_message_caps_listing() {
        let missing: Vec<(String, String)> = (0..25)
            .map(|i| (format!("{i:07x}"), format!("commit {i}")))
            .collect();
        let msg = diverged_content_message("b", "main", &missing, 0);
        assert!(msg.contains("commit 19"));
        assert!(!msg.contains("commit 20"));
        assert!(msg.contains("(+5 more)"));
        assert!(!msg.contains("not in local HEAD"));
    }

    #[test]
    fn squash_merge_api_args_binds_sha_and_prints_squash_sha() {
        let args = squash_merge_api_args(17, "deadbeef", None);
        assert_eq!(
            args,
            vec![
                "api",
                "-X",
                "PUT",
                "repos/:owner/:repo/pulls/17/merge",
                "-f",
                "merge_method=squash",
                "-f",
                "sha=deadbeef",
                "--jq",
                ".sha"
            ]
        );
    }

    #[test]
    fn squash_merge_api_args_carries_message_before_jq() {
        let args = squash_merge_api_args(3, "abc", Some("feat: x\n\nbody text"));
        assert!(args.contains(&"sha=abc".to_string()));
        assert!(args.contains(&"commit_title=feat: x".to_string()));
        assert!(args.contains(&"commit_message=body text".to_string()));
        assert_eq!(&args[args.len() - 2..], ["--jq", ".sha"]);
    }

    #[test]
    fn is_hex_sha_accepts_only_full_hex() {
        assert!(is_hex_sha(&"a".repeat(40)));
        assert!(is_hex_sha(&"0".repeat(64)));
        assert!(!is_hex_sha(""));
        assert!(!is_hex_sha("abc123"));
        assert!(!is_hex_sha(&"g".repeat(40)));
    }

    #[test]
    fn verify_squash_commit_ok_when_squash_tree_is_gated_tree() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let head = head_sha(&repo).unwrap();
        let tree = git_in_wt(&t, &wt, &["rev-parse", "HEAD^{tree}"]);
        let squash = t.git_output(&["commit-tree", &tree, "-p", "main", "-m", "squash"]);
        verify_squash_commit(&repo, &squash, &head).unwrap();
    }

    #[test]
    fn verify_squash_commit_ok_when_target_advanced() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let head = head_sha(&repo).unwrap();
        // Target moves after gating; GitHub's squash is the 3-way merge onto it.
        std::fs::write(t.root_path().join("other.txt"), "other").unwrap();
        t.run_git(&["add", "other.txt"]);
        t.run_git(&["commit", "-m", "unrelated target commit"]);
        let new_main = t.git_output(&["rev-parse", "main"]);
        let merged = t.git_output(&["merge-tree", "--write-tree", &new_main, &head]);
        let tree = merged.lines().next().unwrap();
        let squash = t.git_output(&["commit-tree", tree, "-p", &new_main, "-m", "squash"]);
        verify_squash_commit(&repo, &squash, &head).unwrap();
    }

    #[test]
    fn verify_squash_commit_err_on_dropped_content() {
        let (t, wt) = pushed_feature();
        // Squash of the stale remote head; local HEAD has an extra commit.
        let stale_tree = git_in_wt(&t, &wt, &["rev-parse", "HEAD^{tree}"]);
        t.commit_in_worktree(&wt, "b.txt", "b", "commit B unpushed");
        let repo = Repository::at(&wt).unwrap();
        let head = head_sha(&repo).unwrap();
        let squash = t.git_output(&["commit-tree", &stale_tree, "-p", "main", "-m", "squash"]);
        let main_sha = t.git_output(&["rev-parse", "main"]);

        let err = verify_squash_commit(&repo, &squash, &head)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&squash), "got: {err}");
        assert!(err.contains(&head), "got: {err}");
        assert!(err.contains(&main_sha), "got: {err}");
        assert!(err.contains("b.txt"), "diff names the dropped file: {err}");
    }

    #[test]
    fn verify_squash_commit_err_when_commit_missing() {
        let (_t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let head = head_sha(&repo).unwrap();
        let err = verify_squash_commit(&repo, &"1".repeat(40), &head).unwrap_err();
        assert!(format!("{err:#}").contains("not present"));
    }

    // ---- gh error classification: status comes from stderr, never argv ----

    fn gh_err(args: &[&str], stderr: &str) -> anyhow::Error {
        GhError {
            args: format!("{args:?}"),
            stderr: stderr.to_string(),
        }
        .into()
    }

    #[test]
    fn gh_http_status_reads_the_status_suffix() {
        let e = gh_err(&["api"], "gh: Head branch was modified. (HTTP 409)");
        assert_eq!(gh_http_status(&e), Some(409));
        let e = gh_err(&["api"], "gh: Reference does not exist (HTTP 422)");
        assert_eq!(gh_http_status(&e), Some(422));
    }

    #[test]
    fn gh_http_status_ignores_409_in_pr_number_and_timeouts() {
        // PR #1409 in the argv and URL; the failure is a read timeout after
        // GitHub may already have merged. Not a 409.
        let e = gh_err(
            &["api", "-X", "PUT", "repos/:owner/:repo/pulls/1409/merge"],
            "Put \"https://api.github.com/repos/o/repo-409/pulls/1409/merge\": \
context deadline exceeded (Client.Timeout exceeded while awaiting headers)",
        );
        assert_eq!(gh_http_status(&e), None);
    }

    #[test]
    fn gh_http_status_none_for_non_gh_errors() {
        assert_eq!(gh_http_status(&anyhow!("HTTP 409")), None);
    }

    #[test]
    fn ref_already_gone_accepts_422_and_missing_reference() {
        assert!(is_ref_already_gone(&gh_err(
            &["api"],
            "gh: Reference does not exist (HTTP 422)"
        )));
        assert!(is_ref_already_gone(&gh_err(
            &["api"],
            "Reference does not exist"
        )));
    }

    #[test]
    fn ref_already_gone_rejects_403_on_branch_named_with_422() {
        // The branch name puts `422` in the argv and the ref path.
        let e = gh_err(
            &[
                "api",
                "-X",
                "DELETE",
                &branch_ref_api_path("fix/brw-422abc"),
            ],
            "gh: Resource not accessible by integration (HTTP 403)",
        );
        assert!(e.to_string().contains("422"), "the Display holds the name");
        assert!(!is_ref_already_gone(&e));
        let e = gh_err(
            &[
                "api",
                "-X",
                "DELETE",
                &branch_ref_api_path("fix/brw-422abc"),
            ],
            "dial tcp: lookup api.github.com: no such host",
        );
        assert!(!is_ref_already_gone(&e));
    }

    // ---- F1: the equal-tree guard must also predict GitHub's squash ----

    /// Remote: A then B (based on main M1). Target then advances to M2 and local
    /// is re-squashed onto M2 with the same tree as the remote head.
    fn diverged_on_newer_target() -> (TestRepo, std::path::PathBuf) {
        let (t, wt) = pushed_feature();
        t.commit_in_worktree(&wt, "g.txt", "g", "commit B");
        t.run_git_in(&wt, &["push", "origin", "feature"]);
        std::fs::write(t.root_path().join("m2.txt"), "m2").unwrap();
        t.run_git(&["add", "m2.txt"]);
        t.run_git(&["commit", "-m", "M2 on main"]);
        t.run_git(&["push", "origin", "main"]);
        t.run_git_in(&wt, &["reset", "--soft", "main"]);
        t.run_git_in(&wt, &["commit", "-m", "squashed A+B on M2"]);
        (t, wt)
    }

    #[test]
    fn github_squash_check_refuses_equal_tree_head_based_on_older_target() {
        let (_t, wt) = diverged_on_newer_target();
        let repo = Repository::at(&wt).unwrap();
        assert!(matches!(
            classify_remote_state(&repo, "feature").unwrap(),
            RemoteState::Diverges { .. }
        ));
        assert!(
            remote_tree_matches_local(&repo, "feature").unwrap(),
            "the equal-tree guard alone passes this head"
        );
        let err = ensure_github_squash_matches_gated(&repo, "feature", "main")
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("refusing to squash-merge"), "got: {err}");
        assert!(err.contains("older main"), "got: {err}");
        assert!(
            err.contains("feature-v2") && err.contains("restack"),
            "got: {err}"
        );
    }

    #[test]
    fn github_squash_check_passes_equal_tree_on_current_target() {
        let (t, wt) = pushed_feature();
        t.commit_in_worktree(&wt, "g.txt", "g", "commit B");
        t.run_git_in(&wt, &["push", "origin", "feature"]);
        t.run_git_in(&wt, &["reset", "--soft", "main"]);
        t.run_git_in(&wt, &["commit", "-m", "squashed A+B"]);
        let repo = Repository::at(&wt).unwrap();
        ensure_github_squash_matches_gated(&repo, "feature", "main").unwrap();
    }
}
