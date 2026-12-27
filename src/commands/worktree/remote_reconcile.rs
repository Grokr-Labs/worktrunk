//! Remote-aware push for `wt merge`.
//!
//! Publishing pushes the feature branch to origin, opens or reuses a PR and has
//! GitHub squash-merge it bound to the head wt gated. The branch on origin must
//! never hold a commit the local branch lacks: wt does not fold in commits
//! someone else pushed (it would be vouching for content no gate saw), so
//! [`ensure_no_foreign_commits`] stops the merge and tells the user to pull.
//!
//! ## Module placement
//!
//! Lives next to `push.rs` because it is the policy layer around the actual
//! `git push` — a push that knows about GitHub PRs and server-side squash
//! instead of force-pushing.

use anyhow::{Context, anyhow};
use worktrunk::git::Repository;
use worktrunk::shell_exec::Cmd;

use super::rebase_landing::{self, LandingReport, RebaseLanding, RebaseRequest};

/// Snapshot of how local HEAD relates to `origin/<branch>`.
///
/// Produced once per reconciliation run by [`classify_remote_state`].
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

    /// Local and remote have each got commits the other lacks. The remote's
    /// extra commits are foreign: `wt merge` stops (see
    /// [`ensure_no_foreign_commits`]).
    Diverges,

    /// Remote is strictly ahead of local (someone pushed while we were
    /// working). The remote's extra commits are foreign: `wt merge` stops.
    Ahead,
}

/// Classify the remote state of `branch` relative to local HEAD.
///
/// Fetches `origin/<branch>` first so the tracking ref is fresh. Returns
/// [`RemoteState::Absent`] if the remote branch does not exist.
pub fn classify_remote_state(repo: &Repository, branch: &str) -> anyhow::Result<RemoteState> {
    if !origin_has_branch(repo, branch)? {
        return Ok(RemoteState::Absent);
    }

    // Fetch so origin/<branch> is current before comparing.
    fetch_origin_branch(repo, branch).context("failed to fetch origin/<branch>")?;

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
        Ok(RemoteState::Diverges)
    }
}

/// Whether `origin` has the branch `refs/heads/<branch>`.
///
/// Asks origin directly (`ls-remote`), touching no local refs. The full ref name
/// is queried because `ls-remote` tail-matches short patterns: `feature` would
/// also match `old/feature`.
pub fn origin_has_branch(repo: &Repository, branch: &str) -> anyhow::Result<bool> {
    let ls_remote = repo
        .run_command(&[
            "ls-remote",
            "--heads",
            "origin",
            &format!("refs/heads/{branch}"),
        ])
        .context("failed to query origin for branch state")?;
    Ok(!ls_remote.trim().is_empty())
}

/// Fetch `branch` from origin into `refs/remotes/origin/<branch>`.
///
/// The destination is spelled out because `git fetch origin <branch>` only
/// updates the tracking ref when `remote.origin.fetch` happens to match it; with a
/// narrowed fetch refspec it would leave `origin/<branch>` stale while reporting
/// success, and every comparison against it would read old data.
pub fn fetch_origin_branch(repo: &Repository, branch: &str) -> anyhow::Result<()> {
    repo.run_command(&[
        "fetch",
        "origin",
        &format!("+refs/heads/{branch}:refs/remotes/origin/{branch}"),
    ])
    .map(|_| ())
}

pub(super) fn count_commits(repo: &Repository, range: &str) -> anyhow::Result<u32> {
    let out = repo.run_command(&["rev-list", "--count", range])?;
    out.trim()
        .parse::<u32>()
        .with_context(|| format!("failed to parse commit count for range {range}"))
}

/// The head the pre-merge gates passed on.
///
/// Recorded by `wt merge` the moment the gates pass. The `wt/pre-merge` status
/// is only ever posted on a commit whose tree equals [`GatedHead::tree`]: a
/// status on a tree the gates never ran on is a false green.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatedHead {
    /// Commit HEAD pointed at when the gates passed.
    pub commit: String,
    /// Tree of [`GatedHead::commit`].
    pub tree: String,
    /// How many gate commands ran on [`GatedHead::commit`].
    pub gates: usize,
    /// How many gate commands were not re-run because the paths the target
    /// advanced by cannot affect them (they passed on an earlier head).
    pub carried: usize,
    /// The `origin/<target>` commit the gated head sits directly on. Set only
    /// for a rebase landing, which lands the head's commits one-for-one onto
    /// exactly this base and verifies that afterwards.
    pub base: Option<String>,
}

impl GatedHead {
    /// Record the current HEAD as the head `gates` gate command(s) passed on.
    pub fn at_head(repo: &Repository, gates: usize) -> anyhow::Result<Self> {
        Ok(Self {
            commit: head_sha(repo)?,
            tree: rev_parse(repo, "HEAD^{tree}")?,
            gates,
            carried: 0,
            base: None,
        })
    }

    /// Record the `origin/<target>` commit the gated head sits on.
    pub fn with_base(mut self, base: String) -> Self {
        self.base = Some(base);
        self
    }

    /// Record that `carried` gate command(s) were skipped as unaffected.
    pub fn with_carried(mut self, carried: usize) -> Self {
        self.carried = carried;
        self
    }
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

    /// `[merge].draft = true`: pushed and opened a draft PR, but skipped the
    /// auto-merge step because GitHub's merge API rejects drafts (HTTP 405).
    /// The operator marks the PR ready-for-review and re-runs `wt merge` to
    /// land it.
    OpenedDraftPr { pr_number: u32 },
}

/// Commits reachable from `origin/<branch>` but not from HEAD (short sha, subject).
///
/// Reads the tracking ref as it stands; callers fetch first.
fn foreign_commits(repo: &Repository, branch: &str) -> anyhow::Result<Vec<(String, String)>> {
    let out = repo
        .run_command(&["log", "--format=%h %s", &format!("HEAD..origin/{branch}")])
        .context("failed to list commits on origin that local HEAD lacks")?;
    Ok(out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| match l.split_once(' ') {
            Some((sha, subject)) => (sha.to_string(), subject.to_string()),
            None => (l.to_string(), String::new()),
        })
        .collect())
}

/// What wt had already done when it stopped on foreign commits, so the stop
/// message states what actually happened.
#[derive(Debug, Clone, Copy)]
pub(super) enum StopPoint {
    /// Stopped before pushing: nothing reached origin.
    BeforePush,
    /// Stopped inside `land_pr`: the branch was pushed and PR `pr_number` is open.
    AfterPush { pr_number: u32 },
}

impl StopPoint {
    fn what_happened(self) -> String {
        match self {
            StopPoint::BeforePush => "Nothing was pushed, posted or merged.".to_string(),
            StopPoint::AfterPush { pr_number } => format!(
                "The branch was pushed (PR #{pr_number} is open) but no status was posted \
and nothing was merged."
            ),
        }
    }
}

/// Stop unless local HEAD contains every commit on `origin/<branch>`.
///
/// wt never folds in commits someone else pushed to the branch: the gates ran on
/// local HEAD, so anything else on origin is content no gate saw. No rebase onto
/// it, no merge of it, no discarding it — the merge stops, names the commits and
/// tells the user to pull and re-run. An equal-tree commit is no exception.
///
/// Fetches `origin/<branch>` first, so the answer is current. A branch absent
/// from origin has nothing foreign. For callers that have not pushed yet.
pub fn ensure_no_foreign_commits(repo: &Repository, branch: &str) -> anyhow::Result<()> {
    ensure_no_foreign_commits_at(repo, branch, StopPoint::BeforePush)
}

pub(super) fn ensure_no_foreign_commits_at(
    repo: &Repository,
    branch: &str,
    stop: StopPoint,
) -> anyhow::Result<()> {
    if !origin_has_branch(repo, branch)? {
        return Ok(());
    }
    fetch_origin_branch(repo, branch).context("failed to fetch origin/<branch>")?;
    let foreign = foreign_commits(repo, branch)?;
    if foreign.is_empty() {
        return Ok(());
    }
    Err(foreign_commits_error(repo, branch, &foreign, stop)?)
}

/// Maximum number of foreign commits listed in the stop message.
const MAX_LISTED_COMMITS: usize = 20;

/// The stop error: a one-line header with the commit listing and remedy as its
/// cause, which `wt` prints in a gutter under the header.
///
/// The pull command depends on the shape: with origin strictly ahead,
/// `git pull --ff-only` works; once local has commits origin lacks, a plain
/// `git pull` exits 128 on default git config, so it suggests `--rebase`. The
/// remote and branch are named so the command works without an upstream.
fn foreign_commits_error(
    repo: &Repository,
    branch: &str,
    foreign: &[(String, String)],
    stop: StopPoint,
) -> anyhow::Result<anyhow::Error> {
    let mut listed = String::new();
    for (sha, subject) in foreign.iter().take(MAX_LISTED_COMMITS) {
        listed.push_str(&format!("{sha} {subject}\n"));
    }
    if foreign.len() > MAX_LISTED_COMMITS {
        listed.push_str(&format!("(+{} more)\n", foreign.len() - MAX_LISTED_COMMITS));
    }
    let local_only = count_commits(repo, &format!("origin/{branch}..HEAD"))?;
    let pull = if local_only == 0 {
        format!("`git pull --ff-only origin {branch}`")
    } else {
        format!("`git pull --rebase origin {branch}`")
    };
    let happened = stop.what_happened();
    Ok(anyhow!(
        "{listed}wt does not fold in commits someone else pushed. {happened} Run {pull} in this \
worktree to bring them in, then re-run `wt merge`, which gates the result again."
    )
    .context(format!(
        "origin/{branch} has {} commit(s) that this branch does not",
        foreign.len()
    )))
}

/// Push the feature branch to origin and have GitHub squash-merge it.
///
/// * `repo` — the repository to operate on.
/// * `branch` — the feature branch being merged (local current branch).
/// * `target_branch` — the merge target (usually `main`).
/// * `auto_open_pr_if_missing` — whether to auto-create a PR when none exists.
/// * `draft` — when `true` AND we auto-create the PR, open it as a draft and
///   skip the squash-merge step (GitHub rejects merges of drafts with HTTP 405).
///   Returns [`ReconcileOutcome::OpenedDraftPr`] so the caller can prompt the
///   operator to mark the PR ready and re-invoke `wt merge`.
/// * `gated` — the head the pre-merge gates passed on. `Some` posts the
///   `wt/pre-merge` commit status before the squash-merge, and only on a commit
///   whose tree equals the gated tree. `None` (gates skipped or declined) posts
///   nothing.
///
/// Errors, before pushing anything, when `origin/<branch>` holds a commit local
/// HEAD lacks ([`ensure_no_foreign_commits`]).
pub fn reconcile_and_push(
    repo: &Repository,
    branch: &str,
    target_branch: &str,
    auto_open_pr_if_missing: bool,
    draft: bool,
    squash_message: Option<&str>,
    gated: Option<&GatedHead>,
) -> anyhow::Result<ReconcileOutcome> {
    reconcile_and_push_with(
        repo,
        branch,
        target_branch,
        auto_open_pr_if_missing,
        draft,
        squash_message,
        gated,
        None,
    )
    .map(|(outcome, _)| outcome)
}

/// [`reconcile_and_push`] with an optional rebase landing.
///
/// With `rebase`, GitHub lands the branch's commits one-for-one (`rebase`
/// merge) instead of squashing, and the report says what landed. The branch must
/// not be on origin yet and `gated` must carry its base; `squash_message` is
/// ignored.
#[allow(clippy::too_many_arguments)]
pub fn reconcile_and_push_with(
    repo: &Repository,
    branch: &str,
    target_branch: &str,
    auto_open_pr_if_missing: bool,
    draft: bool,
    squash_message: Option<&str>,
    gated: Option<&GatedHead>,
    rebase: Option<&RebaseLanding>,
) -> anyhow::Result<(ReconcileOutcome, Option<LandingReport>)> {
    // The tracking ref was just fetched by the classification.
    let state = classify_remote_state(repo, branch)?;
    let outcome_of: fn(u32) -> ReconcileOutcome = match state {
        RemoteState::Absent => {
            repo.run_command(&["push", "-u", "origin", branch])
                .context("initial push to origin failed")?;
            |pr_number| ReconcileOutcome::FirstPush { pr_number }
        }
        _ if rebase.is_some() => {
            return Err(anyhow!(
                "origin already holds '{branch}'; a rebase landing needs a branch name origin \
has not seen. Nothing was pushed or merged."
            ));
        }
        RemoteState::InSync => |pr_number| ReconcileOutcome::AlreadyPushed { pr_number },
        RemoteState::LocalAhead => {
            // Clean fast-forward — push the extra local commits onto the PR branch.
            repo.run_command(&["push", "origin", branch])
                .context("fast-forward push to origin failed")?;
            |pr_number| ReconcileOutcome::FastForwardPushed { pr_number }
        }
        RemoteState::Ahead | RemoteState::Diverges => {
            // Both mean origin holds commits HEAD lacks, so the list is non-empty.
            let foreign = foreign_commits(repo, branch)?;
            return Err(foreign_commits_error(
                repo,
                branch,
                &foreign,
                StopPoint::BeforePush,
            )?);
        }
    };

    // HEAD is what origin now holds, and what the gates (if any) ran on.
    let head = match gated {
        Some(gated) => gated.commit.clone(),
        None => head_sha(repo)?,
    };

    match finalize_via_github(
        repo,
        &FinalizeRequest {
            branch,
            target_branch,
            auto_open_pr_if_missing,
            draft,
            squash_message,
            head: &head,
            gated,
            rebase,
        },
    )? {
        FinalizeOutcome::Merged(pr_number, report) => Ok((outcome_of(pr_number), report)),
        FinalizeOutcome::OpenedDraft(pr_number) => {
            Ok((ReconcileOutcome::OpenedDraftPr { pr_number }, None))
        }
    }
}

/// Internal terminal-step outcome bridging [`finalize_via_github`] and
/// [`reconcile_and_push`]: a draft auto-open is a successful no-merge exit, not
/// an error, but it's not the same shape as the merged outcome either.
enum FinalizeOutcome {
    /// PR exists and was squash-merged via the API.
    Merged(u32, Option<LandingReport>),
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
    /// Head sha on origin that wt gated; the GitHub merge is bound to it and the
    /// merged change must contain exactly its content.
    head: &'a str,
    /// The gated head; `Some` posts the `wt/pre-merge` status, `None` posts none.
    gated: Option<&'a GatedHead>,
    /// `Some` lands by rebase merge instead of squash.
    rebase: Option<&'a RebaseLanding>,
}

/// Open (or find) a PR for `branch` targeting `target_branch`, squash-merge it
/// via GitHub bound to `head`, fetch the new `target_branch` tip, verify the
/// squash commit carries the gated content, delete the remote feature branch,
/// then advance the local target.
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
    if let Some(rebase) = req.rebase {
        return finalize_rebase(repo, req, rebase);
    }
    let (pr_number, just_opened_draft) = match find_open_pr(repo, branch)? {
        Some(n) => (n, false),
        None if req.auto_open_pr_if_missing => (
            open_pr(
                repo,
                branch,
                target_branch,
                req.draft,
                req.squash_message,
                None,
            )?,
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
            head: req.head,
            squash_message: req.squash_message,
            gated: req.gated,
        },
    )?;
    Ok(FinalizeOutcome::Merged(pr_number, None))
}

/// The rebase-landing counterpart of [`finalize_via_github`]: the PR is opened
/// fresh (the branch was never on origin), marked as a rebase landing, and
/// landed by [`rebase_landing::land`].
fn finalize_rebase(
    repo: &Repository,
    req: &FinalizeRequest<'_>,
    rebase: &RebaseLanding,
) -> anyhow::Result<FinalizeOutcome> {
    let gated = req.gated.ok_or_else(|| {
        anyhow!("a rebase landing needs gated hooks; nothing was pushed or merged")
    })?;
    // The branch is on origin now: any failure before a PR exists to land leaves
    // it there, so each one goes through `abandon_unopened`.
    let unopened =
        |e: anyhow::Error| rebase_landing::abandon_unopened(repo, req.branch, req.head, e);
    if let Some(n) = find_open_pr(repo, req.branch).map_err(unopened)? {
        return Err(unopened(anyhow!(
            "PR #{n} is already open for '{}'; a rebase landing opens its own PR. Close it and \
re-run `wt merge`.",
            req.branch
        )));
    }
    let pr_number = open_pr(
        repo,
        req.branch,
        req.target_branch,
        false,
        None,
        Some(rebase.commits),
    )
    .map_err(unopened)?;
    let report = rebase_landing::land(
        repo,
        &RebaseRequest {
            pr_number,
            branch: req.branch,
            target_branch: req.target_branch,
            head: req.head,
            gated,
            landing: rebase,
        },
    )?;
    Ok(FinalizeOutcome::Merged(pr_number, Some(report)))
}

/// Inputs to [`land_pr`].
struct LandRequest<'a> {
    pr_number: u32,
    branch: &'a str,
    target_branch: &'a str,
    /// Head sha wt gated; the merge is bound to it and the merged change must
    /// contain exactly its content.
    head: &'a str,
    squash_message: Option<&'a str>,
    /// The gated head; `Some` posts the `wt/pre-merge` status, `None` posts none.
    gated: Option<&'a GatedHead>,
}

/// Squash-merge a PR bound to `req.head`, then verify before cleaning up.
///
/// Order matters: stop if origin's branch gained a commit HEAD lacks since the
/// push (nothing foreign is vouched for or merged), post the `wt/pre-merge`
/// status on `head` (so a ruleset requiring it admits the merge; refused unless
/// its tree is the gated tree), PUT, fetch the target, verify the squash commit
/// against `head`, delete the remote branch, advance the local target. On a
/// failed verification wt does not delete the remote branch (GitHub may already
/// have, if the repository auto-deletes head branches), and the caller's `?`
/// keeps the local worktree and branch.
fn land_pr(repo: &Repository, req: &LandRequest<'_>) -> anyhow::Result<()> {
    ensure_no_foreign_commits_at(
        repo,
        req.branch,
        StopPoint::AfterPush {
            pr_number: req.pr_number,
        },
    )?;
    rebase_landing::ensure_pr_not_marked(repo, req.branch)?;
    if let Some(gated) = req.gated {
        ensure_tree_is_gated(repo, req.head, gated)?;
        post_premerge_status(repo, req.head, gated)?;
    }
    let squash_sha = squash_merge_pr_via_api(
        repo,
        req.pr_number,
        req.head,
        req.squash_message,
        req.gated.is_some(),
    )
    .context("squash-merge via GitHub REST API failed")?;

    fetch_origin_branch(repo, req.target_branch).with_context(|| {
        format!(
            "PR #{} merged as {squash_sha} but fetching origin/{} to verify it failed",
            req.pr_number, req.target_branch
        )
    })?;
    verify_squash_commit(repo, &squash_sha, req.head).with_context(|| {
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
pub(super) fn advance_target_branch(repo: &Repository, target_branch: &str) -> anyhow::Result<()> {
    fetch_origin_branch(repo, target_branch)?;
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
/// `status_posted` tells a ruleset refusal whether wt posted `wt/pre-merge` first.
///
/// `gh api` substitutes `:owner` / `:repo` from the repo's primary remote.
fn squash_merge_pr_via_api(
    repo: &Repository,
    pr_number: u32,
    expected_head: &str,
    squash_message: Option<&str>,
    status_posted: bool,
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
            if let Some(refusal) = e
                .downcast_ref::<GhError>()
                .and_then(|g| classify_ruleset_refusal(&g.stderr, status_posted))
            {
                return Err(e.context(refusal));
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

pub(super) fn is_hex_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// DELETE the remote feature branch. Tolerates the branch already being gone
/// (e.g., the squash-merge already deleted it via the repo's auto-delete setting).
pub(super) fn delete_remote_branch(repo: &Repository, branch: &str) -> anyhow::Result<()> {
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
pub(super) fn gh_http_status(e: &anyhow::Error) -> Option<u16> {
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
pub(super) fn pr_merge_api_path(pr_number: u32) -> String {
    format!("repos/:owner/:repo/pulls/{pr_number}/merge")
}

/// GitHub REST API path for the git ref of a remote branch.
pub(super) fn branch_ref_api_path(branch: &str) -> String {
    format!("repos/:owner/:repo/git/refs/heads/{branch}")
}

/// Tree of the clean three-way merge of `theirs` into `ours`.
pub(super) fn merge_tree(repo: &Repository, ours: &str, theirs: &str) -> anyhow::Result<String> {
    Ok(repo
        .run_command(&["merge-tree", "--write-tree", ours, theirs])?
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string())
}

pub(super) fn rev_parse(repo: &Repository, rev: &str) -> anyhow::Result<String> {
    Ok(repo
        .run_command(&["rev-parse", "--verify", rev])
        .with_context(|| format!("failed to resolve {rev}"))?
        .trim()
        .to_string())
}

pub(super) fn head_sha(repo: &Repository) -> anyhow::Result<String> {
    rev_parse(repo, "HEAD")
}

pub(super) fn find_open_pr(repo: &Repository, branch: &str) -> anyhow::Result<Option<u32>> {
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
    rebase_commits: Option<u32>,
) -> anyhow::Result<u32> {
    if let Some(commits) = rebase_commits {
        let (title, body) = rebase_landing::pr_text(repo, branch, target_branch, commits)?;
        return create_pr(repo, branch, target_branch, false, &title, &body);
    }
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
    create_pr(repo, branch, target_branch, draft, &title, &body)
}

fn create_pr(
    repo: &Repository,
    branch: &str,
    target_branch: &str,
    draft: bool,
    title: &str,
    body: &str,
) -> anyhow::Result<u32> {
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
        title,
        "--body",
        body,
    ]);
    let out = gh(repo, &args)?;
    parse_pr_number_from_url(&out)
        .with_context(|| format!("failed to parse PR number from gh output: {out:?}"))
}

pub(super) fn commit_subject(repo: &Repository, commit: &str) -> anyhow::Result<String> {
    Ok(repo
        .run_command(&["log", "-1", "--format=%s", commit])?
        .trim()
        .to_string())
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
pub(super) fn gh(repo: &Repository, args: &[&str]) -> anyhow::Result<String> {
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

/// Commit-status context wt posts once the pre-merge gates passed on the head
/// it merges. A ruleset requiring this context admits wt's squash-merge.
pub const PREMERGE_STATUS_CONTEXT: &str = "wt/pre-merge";

/// GitHub's limit for a commit status description.
const STATUS_DESCRIPTION_MAX_CHARS: usize = 140;

/// Fail before anything is pushed or committed unless `gh` can authenticate.
///
/// Publishing needs `gh` for the PR, the status and the squash-merge; falling
/// back to a silent local merge would hide that the branch never went through
/// GitHub. `--hostname github.com` scopes the check to the host being published
/// to: without it `gh auth status` fails when any other configured host is bad.
pub fn ensure_gh_auth(repo: &Repository) -> anyhow::Result<()> {
    let host = repo.origin_on_github_com().then_some("github.com");
    let mut args = vec!["auth", "status"];
    if let Some(host) = host {
        args.extend(["--hostname", host]);
    }
    match gh(repo, &args) {
        Ok(_) => Ok(()),
        Err(e) => {
            let installed = e.downcast_ref::<GhError>().is_some();
            Err(e.context(gh_auth_error(installed, host)))
        }
    }
}

/// Message for a failed [`ensure_gh_auth`]; `installed` is false when `gh`
/// could not be run at all.
fn gh_auth_error(installed: bool, host: Option<&str>) -> String {
    let problem = if installed {
        match host {
            Some(host) => format!("`gh` is not authenticated for {host}"),
            None => "`gh` is not authenticated".to_string(),
        }
    } else {
        "`gh` (the GitHub CLI) is not installed or could not be run".to_string()
    };
    let fix = if installed {
        "run `gh auth login`"
    } else {
        "install it (https://cli.github.com) and run `gh auth login`"
    };
    format!(
        "wt merge publishes through GitHub, but {problem}. Nothing was pushed or merged. \
To publish, {fix}, then re-run. To merge locally instead, set `[merge] push_to_origin = false` \
in your wt config."
    )
}

/// Description for the `wt/pre-merge` status, within GitHub's 140-character limit.
fn premerge_status_description(gates: usize, carried: usize) -> String {
    let mut description = format!("wt pre-merge: {gates} gate(s) passed locally");
    if carried > 0 {
        description.push_str(&format!(
            ", {carried} carried from an earlier head (unaffected)"
        ));
    }
    description
        .chars()
        .take(STATUS_DESCRIPTION_MAX_CHARS)
        .collect()
}

/// Refuse to vouch for `sha` unless its tree is the tree the gates ran on.
///
/// The merge is squash-merged from `sha`, so the status on it is the claim that
/// the merged content passed the gates.
pub(super) fn ensure_tree_is_gated(
    repo: &Repository,
    sha: &str,
    gated: &GatedHead,
) -> anyhow::Result<()> {
    let tree = rev_parse(repo, &format!("{sha}^{{tree}}"))?;
    if tree == gated.tree {
        return Ok(());
    }
    Err(anyhow!(
        "refusing to post `{PREMERGE_STATUS_CONTEXT}` on {sha}: its tree {tree} is not the tree \
{} the gates passed on (commit {}). Nothing was merged. Re-run `wt merge` so the gates run on the \
current branch.",
        gated.tree,
        gated.commit
    ))
}

/// Post the `wt/pre-merge` success status on `sha`. Called only after the gates
/// passed on that exact head and before the squash-merge, so a ruleset requiring
/// the context admits the merge. A failure is an error: merging without the
/// status would be refused by that ruleset anyway, and a silent skip would hide it.
pub(super) fn post_premerge_status(
    repo: &Repository,
    sha: &str,
    gated: &GatedHead,
) -> anyhow::Result<()> {
    let path = format!("repos/:owner/:repo/statuses/{sha}");
    let context = format!("context={PREMERGE_STATUS_CONTEXT}");
    let description = format!(
        "description={}",
        premerge_status_description(gated.gates, gated.carried)
    );
    gh(
        repo,
        &[
            "api",
            "-X",
            "POST",
            &path,
            "-f",
            "state=success",
            "-f",
            &context,
            "-f",
            &description,
        ],
    )
    .map(|_| ())
    .with_context(|| {
        format!(
            "failed to post the `{PREMERGE_STATUS_CONTEXT}` commit status on {sha}; nothing was \
merged (HTTP 403 means the token cannot write commit statuses)"
        )
    })
}

/// Remedy shared by every ruleset refusal that wt cannot satisfy.
const RULESET_REMEDY: &str = "wt gates merges locally and runs no CI. Move those checks into \
`[[pre-merge]]` gates and require only the `wt/pre-merge` status in the ruleset.";

/// Turn a refused merge PUT into a message naming the ruleset requirement, or
/// `None` when the failure is not a ruleset refusal (a timeout, a draft PR).
///
/// `status_posted` is whether wt posted `wt/pre-merge` before the PUT: a ruleset
/// that still wants the status then rejected the one wt posted, which is a
/// different fault (and a different fix) from gates that never ran.
///
/// Classified on stderr text, not the HTTP status: a draft PR is also a 405.
pub(super) fn classify_ruleset_refusal(stderr: &str, status_posted: bool) -> Option<String> {
    let checks = required_status_checks(stderr);
    if checks.iter().any(|c| c == PREMERGE_STATUS_CONTEXT) {
        if status_posted {
            return Some(format!(
                "GitHub refused the squash-merge: the ruleset requires the \
`{PREMERGE_STATUS_CONTEXT}` status and rejected the one wt posted after the pre-merge gates \
passed. The usual cause is a source restriction on that required check (limited to a GitHub App \
other than the token wt posts with). In the ruleset, set the `{PREMERGE_STATUS_CONTEXT}` check's \
source to \"Any source\", or to the app that owns wt's token. Nothing was merged."
            ));
        }
        return Some(format!(
            "GitHub refused the squash-merge: the ruleset requires the \
`{PREMERGE_STATUS_CONTEXT}` status and it is not satisfied. wt posts it only after the pre-merge \
gates pass, so the gates were skipped (`--no-hooks`, declined approval or `verify = false`). \
Re-run `wt merge` with hooks enabled. Nothing was merged."
        ));
    }
    if !checks.is_empty() {
        let names = checks
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(", ");
        return Some(format!(
            "GitHub refused the squash-merge: a ruleset requires the status check(s) {names}, \
which wt does not run. {RULESET_REMEDY} Nothing was merged."
        ));
    }
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("merge queue") {
        return Some(format!(
            "GitHub refused the squash-merge: the target branch requires its merge queue, which \
a direct squash-merge bypasses. {RULESET_REMEDY} Remove the merge-queue rule. Nothing was merged."
        ));
    }
    let rule_markers = [
        "repository rule violations",
        "required status check",
        "base branch policy prohibits",
    ];
    if rule_markers.iter().any(|m| lower.contains(m)) {
        return Some(format!(
            "GitHub refused the squash-merge for a ruleset or branch-protection requirement wt \
cannot satisfy (GitHub's message is below). {RULESET_REMEDY} Nothing was merged."
        ));
    }
    None
}

/// Names from every `Required status check "<name>" is expected` in `stderr`.
fn required_status_checks(stderr: &str) -> Vec<String> {
    const MARKER: &str = "Required status check \"";
    stderr
        .match_indices(MARKER)
        .filter_map(|(at, marker)| {
            let rest = &stderr[at + marker.len()..];
            rest.split_once('"').map(|(name, _)| name.to_string())
        })
        .collect()
}

/// A failed `gh` invocation. Typed so callers can inspect stderr (never the
/// argument list, which may contain hex that looks like an HTTP status).
#[derive(Debug)]
pub(super) struct GhError {
    pub(super) args: String,
    pub(super) stderr: String,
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
        assert_eq!(
            classify_remote_state(&repo, "feature").unwrap(),
            RemoteState::Diverges
        );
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

    // ---- origin holds commits local HEAD lacks: wt stops, never folds them in ----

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
    fn diverged_origin_stops_naming_the_foreign_commit_and_pushes_nothing() {
        let (t, wt) = pushed_feature();
        recreate_with_unpushed_commits(&t, &wt);
        let repo = Repository::at(&wt).unwrap();
        assert_eq!(
            classify_remote_state(&repo, "feature").unwrap(),
            RemoteState::Diverges
        );
        let origin_before = git_in_wt(&t, &wt, &["rev-parse", "origin/feature"]);
        let foreign_short = git_in_wt(&t, &wt, &["rev-parse", "--short", "origin/feature"]);

        let err = format!(
            "{:#}",
            reconcile_and_push(&repo, "feature", "main", false, false, None, None).unwrap_err()
        );

        // Pure-git stop: had it reached gh, the error would be about gh.
        assert!(
            err.starts_with("origin/feature has 1 commit(s)"),
            "got: {err}"
        );
        assert!(err.contains(&foreign_short), "names origin's commit: {err}");
        assert!(err.contains("commit A"), "names its subject: {err}");
        assert!(
            !err.contains("commit B unpushed"),
            "lists only origin's: {err}"
        );
        assert!(err.contains("git pull"), "tells the user to pull: {err}");
        assert_eq!(
            git_in_wt(&t, &wt, &["ls-remote", "origin", "feature"])
                .split_whitespace()
                .next()
                .unwrap(),
            origin_before,
            "the stop must not push"
        );
    }

    #[test]
    fn ahead_origin_stops_and_leaves_head_and_origin_alone() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let gated = GatedHead::at_head(&repo, 1).unwrap();
        // Another session pushes commit B; local stays at the gated commit A.
        t.commit_in_worktree(&wt, "b.txt", "b", "commit B from another session");
        t.run_git_in(&wt, &["push", "origin", "feature"]);
        let remote_b = head_sha(&repo).unwrap();
        t.run_git_in(&wt, &["reset", "--hard", &gated.commit]);

        let err = format!(
            "{:#}",
            reconcile_and_push(&repo, "feature", "main", false, false, None, Some(&gated))
                .unwrap_err()
        );

        // Reaching this message (not a gh error) proves the Ahead arm was entered
        // and stopped before any gh call.
        assert!(err.contains("commit B from another session"), "{err}");
        assert!(err.contains("git pull"), "{err}");
        assert_eq!(head_sha(&repo).unwrap(), gated.commit, "HEAD untouched");
        assert_eq!(
            git_in_wt(&t, &wt, &["rev-parse", "origin/feature"]),
            remote_b
        );
    }

    #[test]
    fn ensure_no_foreign_commits_passes_when_origin_is_equal_ahead_or_absent() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        ensure_no_foreign_commits(&repo, "feature").unwrap();
        t.commit_in_worktree(&wt, "g.txt", "g", "local only");
        ensure_no_foreign_commits(&repo, "feature").unwrap();
        ensure_no_foreign_commits(&repo, "never-pushed").unwrap();
    }

    #[test]
    fn ensure_no_foreign_commits_stops_on_an_equal_tree_empty_commit() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let a = head_sha(&repo).unwrap();
        t.run_git_in(
            &wt,
            &["commit", "--allow-empty", "-m", "empty X from elsewhere"],
        );
        t.run_git_in(&wt, &["push", "origin", "feature"]);
        t.run_git_in(&wt, &["reset", "--hard", &a]);

        let err = format!(
            "{:#}",
            ensure_no_foreign_commits(&repo, "feature").unwrap_err()
        );
        assert!(
            err.contains("empty X from elsewhere"),
            "no special case: {err}"
        );
    }

    #[test]
    fn ensure_no_foreign_commits_fetches_so_a_stale_tracking_ref_cannot_hide_a_push() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let clone = t.home_path().join("other-session");
        let origin = t.remote_path().expect("bare origin").to_path_buf();
        t.run_git(&[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            clone.to_str().unwrap(),
        ]);
        t.run_git_in(&clone, &["config", "user.email", "t@example.com"]);
        t.run_git_in(&clone, &["config", "user.name", "t"]);
        t.run_git_in(&clone, &["checkout", "-q", "feature"]);
        t.commit_in_worktree(&clone, "x.txt", "x", "X pushed from another clone");
        t.run_git_in(&clone, &["push", "-q", "origin", "feature"]);

        // This worktree has not fetched since: origin/feature is stale here.
        let err = format!(
            "{:#}",
            ensure_no_foreign_commits(&repo, "feature").unwrap_err()
        );
        assert!(err.contains("X pushed from another clone"), "{err}");
    }

    #[test]
    fn foreign_commits_error_lists_commits_and_says_pull() {
        let (_t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let foreign = vec![
            ("abc1234".to_string(), "add widget".to_string()),
            ("def5678".to_string(), "fix widget".to_string()),
        ];
        let err = foreign_commits_error(&repo, "feature", &foreign, StopPoint::BeforePush).unwrap();
        assert_eq!(
            err.to_string(),
            "origin/feature has 2 commit(s) that this branch does not",
            "the header is one line"
        );
        let msg = format!("{err:#}");
        assert!(msg.contains("abc1234 add widget\ndef5678 fix widget\n"));
        assert!(msg.contains("Nothing was pushed, posted or merged"));
        assert!(
            msg.contains("`git pull --ff-only origin feature`")
                && msg.contains("re-run `wt merge`")
        );
        assert!(!msg.contains("more)"));
    }

    #[test]
    fn foreign_commits_error_after_push_says_the_branch_was_pushed_and_names_the_pr() {
        let (_t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let foreign = vec![("abc1234".to_string(), "add widget".to_string())];
        let stop = StopPoint::AfterPush { pr_number: 42 };
        let msg = format!(
            "{:#}",
            foreign_commits_error(&repo, "feature", &foreign, stop).unwrap()
        );
        assert!(
            msg.contains("The branch was pushed (PR #42 is open)"),
            "{msg}"
        );
        assert!(
            msg.contains("no status was posted and nothing was merged"),
            "{msg}"
        );
        assert!(!msg.contains("Nothing was pushed"), "{msg}");
    }

    #[test]
    fn foreign_commits_error_suggests_ff_only_when_origin_is_ahead_and_rebase_when_diverged() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let a = head_sha(&repo).unwrap();
        t.run_git_in(&wt, &["commit", "--allow-empty", "-m", "from elsewhere"]);
        t.run_git_in(&wt, &["push", "origin", "feature"]);
        t.run_git_in(&wt, &["reset", "--hard", &a]);

        let ahead = format!(
            "{:#}",
            ensure_no_foreign_commits(&repo, "feature").unwrap_err()
        );
        assert!(
            ahead.contains("`git pull --ff-only origin feature`"),
            "{ahead}"
        );
        assert!(!ahead.contains("--rebase"), "{ahead}");

        t.commit_in_worktree(&wt, "local.txt", "l", "local only");
        let diverged = format!(
            "{:#}",
            ensure_no_foreign_commits(&repo, "feature").unwrap_err()
        );
        assert!(
            diverged.contains("`git pull --rebase origin feature`"),
            "{diverged}"
        );
        assert!(!diverged.contains("--ff-only"), "{diverged}");
    }

    #[test]
    fn suggested_pull_command_works_when_branch_has_no_upstream() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let a = head_sha(&repo).unwrap();
        t.run_git_in(&wt, &["commit", "--allow-empty", "-m", "from elsewhere"]);
        t.run_git_in(&wt, &["push", "origin", "feature"]);
        t.run_git_in(&wt, &["reset", "--hard", &a]);
        t.run_git_in(&wt, &["branch", "--unset-upstream"]);

        let msg = format!(
            "{:#}",
            ensure_no_foreign_commits(&repo, "feature").unwrap_err()
        );
        let command = "git pull --ff-only origin feature";
        assert!(msg.contains(&format!("`{command}`")), "{msg}");
        let args: Vec<&str> = command.split_whitespace().skip(1).collect();
        t.run_git_in(&wt, &args);
        assert_eq!(count_commits(&repo, "HEAD..origin/feature").unwrap(), 0);
        assert_eq!(count_commits(&repo, "origin/feature..HEAD").unwrap(), 0);
    }

    #[test]
    fn foreign_commits_error_caps_listing() {
        let (_t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let foreign: Vec<(String, String)> = (0..25)
            .map(|i| (format!("{i:07x}"), format!("commit {i}")))
            .collect();
        let msg = format!(
            "{:#}",
            foreign_commits_error(&repo, "feature", &foreign, StopPoint::BeforePush).unwrap()
        );
        assert!(msg.contains("commit 19"));
        assert!(!msg.contains("commit 20"));
        assert!(msg.contains("(+5 more)"));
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

    // ---- publish guards: gh auth, wt/pre-merge status, ruleset refusals ----

    #[test]
    fn gated_head_records_the_commit_and_its_tree() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let gated = GatedHead::at_head(&repo, 2).unwrap();
        assert_eq!(gated.commit, git_in_wt(&t, &wt, &["rev-parse", "HEAD"]));
        assert_eq!(
            gated.tree,
            git_in_wt(&t, &wt, &["rev-parse", "HEAD^{tree}"])
        );
        assert_eq!(gated.gates, 2);
    }

    #[test]
    fn ensure_tree_is_gated_accepts_a_new_commit_with_the_gated_tree() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let gated = GatedHead::at_head(&repo, 1).unwrap();
        // A different commit, same tree: what an equal-content rebase produces.
        let same_tree = git_in_wt(
            &t,
            &wt,
            &["commit-tree", &gated.tree, "-m", "same tree, new commit"],
        );
        ensure_tree_is_gated(&repo, &same_tree, &gated).unwrap();
    }

    #[test]
    fn ensure_tree_is_gated_refuses_a_commit_with_another_tree() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let gated = GatedHead::at_head(&repo, 1).unwrap();
        t.commit_in_worktree(&wt, "extra.txt", "x", "pushed after gating");
        let extra = head_sha(&repo).unwrap();
        let err = ensure_tree_is_gated(&repo, &extra, &gated)
            .unwrap_err()
            .to_string();
        assert!(err.contains("refusing to post"), "{err}");
        assert!(err.contains(&extra), "names the commit: {err}");
        assert!(err.contains(&gated.tree), "names the gated tree: {err}");
    }

    // ---- the central tree guard and the pre-POST foreign-commit guard in land_pr ----

    fn land_request<'a>(head: &'a str, gated: &'a GatedHead) -> LandRequest<'a> {
        LandRequest {
            pr_number: 1,
            branch: "feature",
            target_branch: "main",
            head,
            squash_message: None,
            gated: Some(gated),
        }
    }

    #[test]
    fn land_pr_refuses_a_head_whose_tree_is_not_the_gated_tree_before_any_gh_call() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let gated = GatedHead::at_head(&repo, 1).unwrap();
        // A commit on a different tree, as if HEAD moved after the gates ran.
        let other_tree = git_in_wt(&t, &wt, &["rev-parse", "main^{tree}"]);
        assert_ne!(other_tree, gated.tree);
        let other = git_in_wt(&t, &wt, &["commit-tree", &other_tree, "-m", "other tree"]);

        let err = land_pr(&repo, &land_request(&other, &gated))
            .unwrap_err()
            .to_string();

        // `ensure_tree_is_gated` is the statement right before the status POST and
        // the merge PUT: its message, not a gh error, proves neither was reached.
        assert!(err.contains("refusing to post"), "{err}");
        assert!(err.contains(&other), "{err}");
        assert!(!err.contains("failed to post"), "no POST attempted: {err}");
        assert!(!err.contains("squash-merge"), "no PUT attempted: {err}");
    }

    #[test]
    fn land_pr_stops_on_a_commit_pushed_to_origin_since_the_push() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        let gated = GatedHead::at_head(&repo, 1).unwrap();
        let clone = t.home_path().join("late-clone");
        let origin = t.remote_path().expect("bare origin").to_path_buf();
        t.run_git(&[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            clone.to_str().unwrap(),
        ]);
        t.run_git_in(&clone, &["config", "user.email", "t@example.com"]);
        t.run_git_in(&clone, &["config", "user.name", "t"]);
        t.run_git_in(&clone, &["checkout", "-q", "feature"]);
        t.commit_in_worktree(&clone, "late.txt", "l", "pushed while wt was landing");
        t.run_git_in(&clone, &["push", "-q", "origin", "feature"]);

        let err = format!(
            "{:#}",
            land_pr(&repo, &land_request(&gated.commit, &gated)).unwrap_err()
        );

        assert!(err.contains("pushed while wt was landing"), "{err}");
        assert!(err.contains("git pull"), "{err}");
        assert!(
            err.contains("The branch was pushed (PR #1 is open)"),
            "land_pr reports what happened: {err}"
        );
        assert!(!err.contains("Nothing was pushed"), "{err}");
        assert!(!err.contains("failed to post"), "no POST attempted: {err}");
    }

    #[test]
    fn origin_has_branch_matches_the_exact_ref_only() {
        let (t, wt) = pushed_feature();
        t.run_git_in(&wt, &["push", "origin", "feature:refs/heads/old/other"]);
        let repo = Repository::at(&wt).unwrap();
        assert!(origin_has_branch(&repo, "feature").unwrap());
        assert!(origin_has_branch(&repo, "old/other").unwrap());
        // `other` tail-matches `old/other` under a short ls-remote pattern.
        assert!(!origin_has_branch(&repo, "other").unwrap());
    }

    #[test]
    fn fetch_origin_branch_updates_the_tracking_ref_when_the_fetch_refspec_omits_it() {
        let (t, wt) = pushed_feature();
        let repo = Repository::at(&wt).unwrap();
        // Narrow the fetch refspec so `main` has no tracking mapping.
        t.run_git(&[
            "config",
            "remote.origin.fetch",
            "+refs/heads/feature:refs/remotes/origin/feature",
        ]);
        let before = git_in_wt(&t, &wt, &["rev-parse", "origin/main"]);
        let clone = t.home_path().join("mover-clone");
        let origin = t.remote_path().expect("bare origin").to_path_buf();
        t.run_git(&[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            clone.to_str().unwrap(),
        ]);
        t.run_git_in(&clone, &["config", "user.email", "t@example.com"]);
        t.run_git_in(&clone, &["config", "user.name", "t"]);
        t.commit_in_worktree(&clone, "moved.txt", "m", "main moved");
        t.run_git_in(&clone, &["push", "-q", "origin", "HEAD:main"]);
        let moved = git_in_wt(&t, &clone, &["rev-parse", "HEAD"]);

        repo.run_command(&["fetch", "origin", "main"]).unwrap();
        assert_eq!(
            git_in_wt(&t, &wt, &["rev-parse", "origin/main"]),
            before,
            "a plain fetch leaves the unmapped tracking ref stale"
        );
        fetch_origin_branch(&repo, "main").unwrap();
        assert_eq!(git_in_wt(&t, &wt, &["rev-parse", "origin/main"]), moved);
    }

    #[test]
    fn gh_auth_error_not_installed_says_install_and_login() {
        let msg = gh_auth_error(false, Some("github.com"));
        assert!(msg.contains("not installed"), "{msg}");
        assert!(msg.contains("gh auth login"), "{msg}");
        assert!(
            msg.contains("push_to_origin = false"),
            "opt-out named: {msg}"
        );
        assert!(msg.contains("Nothing was pushed"), "{msg}");
    }

    #[test]
    fn gh_auth_error_unauthenticated_names_host_and_fix() {
        let msg = gh_auth_error(true, Some("github.com"));
        assert!(msg.contains("not authenticated for github.com"), "{msg}");
        assert!(msg.contains("gh auth login"), "{msg}");
        assert!(!msg.contains("not installed"), "{msg}");
        assert!(msg.contains("push_to_origin = false"), "{msg}");
    }

    #[test]
    fn gh_auth_error_without_host_omits_it() {
        assert!(gh_auth_error(true, None).contains("`gh` is not authenticated."));
    }

    #[test]
    fn premerge_status_description_counts_gates_within_limit() {
        let d = premerge_status_description(3, 0);
        assert!(d.contains('3'), "{d}");
        assert!(!d.contains("carried"), "{d}");
        assert!(d.chars().count() <= STATUS_DESCRIPTION_MAX_CHARS, "{d}");
        let carried = premerge_status_description(1, 2);
        assert!(
            carried.starts_with("wt pre-merge: 1 gate(s) passed locally"),
            "{carried}"
        );
        assert!(carried.contains("2 carried"), "{carried}");
        let huge = premerge_status_description(usize::MAX, usize::MAX);
        assert!(huge.chars().count() <= STATUS_DESCRIPTION_MAX_CHARS);
    }

    #[test]
    fn required_status_checks_extracts_every_name() {
        let stderr = "Repository rule violations found\n\nRequired status check \"build\" is \
expected.\n\nRequired status check \"lint (ubuntu)\" is expected. (HTTP 405)";
        assert_eq!(required_status_checks(stderr), ["build", "lint (ubuntu)"]);
    }

    #[test]
    fn ruleset_refusal_names_required_checks_and_remedy() {
        let stderr = "gh: Repository rule violations found\n\nRequired status check \"build\" is \
expected.\n (HTTP 405)";
        let msg = classify_ruleset_refusal(stderr, false).expect("ruleset refusal");
        assert!(msg.contains("\"build\""), "{msg}");
        assert!(msg.contains("[[pre-merge]]"), "remedy: {msg}");
        assert!(
            msg.contains("only the `wt/pre-merge` status"),
            "remedy: {msg}"
        );
        assert!(msg.contains("Nothing was merged"), "{msg}");
    }

    #[test]
    fn ruleset_refusal_for_wt_status_says_gates_were_skipped() {
        let stderr = "Required status check \"wt/pre-merge\" is expected. (HTTP 405)";
        let msg = classify_ruleset_refusal(stderr, false).expect("ruleset refusal");
        assert!(msg.contains("gates were skipped"), "{msg}");
        assert!(msg.contains("--no-hooks"), "{msg}");
    }

    #[test]
    fn ruleset_refusal_for_a_posted_wt_status_blames_the_ruleset_not_the_gates() {
        let stderr = "Required status check \"wt/pre-merge\" is expected. (HTTP 405)";
        let msg = classify_ruleset_refusal(stderr, true).expect("ruleset refusal");
        assert!(msg.contains("rejected the one wt posted"), "{msg}");
        assert!(msg.contains("source"), "ruleset fix named: {msg}");
        assert!(msg.contains("Any source"), "{msg}");
        assert!(!msg.contains("gates were skipped"), "{msg}");
        assert!(!msg.contains("--no-hooks"), "{msg}");
    }

    #[test]
    fn ruleset_refusal_names_merge_queue() {
        let msg = classify_ruleset_refusal(
            "Changes must be made through the merge queue (HTTP 405)",
            false,
        )
        .expect("ruleset refusal");
        assert!(msg.contains("merge queue"), "{msg}");
        assert!(msg.contains("[[pre-merge]]"), "{msg}");
    }

    #[test]
    fn ruleset_refusal_without_named_check_is_still_classified() {
        let msg =
            classify_ruleset_refusal("gh: Repository rule violations found (HTTP 405)", false)
                .expect("ruleset refusal");
        assert!(msg.contains("ruleset"), "{msg}");
    }

    #[test]
    fn non_ruleset_failures_are_not_classified() {
        assert_eq!(
            classify_ruleset_refusal("gh: Pull Request is still a draft (HTTP 405)", false),
            None
        );
        assert_eq!(
            classify_ruleset_refusal("context deadline exceeded (Client.Timeout exceeded)", true),
            None
        );
        assert_eq!(classify_ruleset_refusal("", false), None);
    }
}
