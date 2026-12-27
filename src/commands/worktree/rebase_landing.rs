//! Rebase landing: `wt merge --rebase-landing`.
//!
//! The default publish path has GitHub squash-merge the PR. A rebase landing has
//! GitHub *rebase*-merge it instead, so N reviewed commits become N commits on
//! the target, each with the tree, message, author and author date wt gated.
//!
//! The flag is opt-in twice: the project must set `[merge] rebase-landing = true`
//! in `.config/wt.toml` as committed on `origin/<target>` (a branch cannot switch
//! it on for itself) and the run must pass `--rebase-landing`.
//!
//! Every refusal that needs no gate result happens in [`refuse_unless_ready`],
//! before `wt merge` commits, runs a gate or pushes. [`land`] then lands the PR
//! bound to the gated sha and verifies the result against the base wt recorded:
//! the landed tip minus N commits must be that base, and each landed commit must
//! equal the gated commit it replaces. A mismatch leaves a hold marker under the
//! repository's git directory and exits with [`EXIT_VERIFY_FAILED`].

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, anyhow};
use serde::{Deserialize, Serialize};
use worktrunk::config::ProjectMergeConfig;
use worktrunk::git::{Repository, WorktrunkError};
use worktrunk::styling::{eprintln, error_message, info_message, warning_message};

use super::super::merge_regate::PROJECT_CONFIG_PATH;
use super::remote_reconcile::{
    GatedHead, GhError, StopPoint, advance_target_branch, classify_ruleset_refusal,
    ensure_no_foreign_commits_at, ensure_tree_is_gated, fetch_origin_branch, gh, gh_http_status,
    is_hex_sha, origin_has_branch, post_premerge_status, pr_merge_api_path, rev_parse,
};

/// Marker line in the PR body of a rebase-landing PR. A run without
/// `--rebase-landing` refuses to squash a PR that carries it.
pub const LANDING_MARKER: &str = "wt-landing: rebase";

/// File under the repository's git directory. Written (pending) right before the
/// merge request and removed once the landing verifies; left in place, rewritten
/// as a hold, when a landing reached the target but did not verify or its outcome
/// is unknown. Whoever runs the train must see it before landing anything else.
pub const HOLD_MARKER_FILE: &str = "wt-rebase-landing-hold";

/// Exit code: the PR landed, but the landed commits did not verify.
pub const EXIT_VERIFY_FAILED: i32 = 3;

/// Exit code: the PR landed and verified, but a step after the landing then failed
/// (cleanup, worktree removal, hooks). Every error after a landing maps here.
pub const EXIT_LANDED_THEN_FAILED: i32 = 4;

/// Exit code: wt could not tell whether the PR landed (the merge request failed
/// and the PR's state could not be read). Nothing was closed or deleted.
pub const EXIT_LANDING_UNKNOWN: i32 = 5;

/// Environment variable that replaces both retry delays (milliseconds); for tests.
const RETRY_DELAY_ENV: &str = "WORKTRUNK_TEST_LANDING_RETRY_DELAY_MS";

/// Tries for the merge PUT: the first plus two retries, after 5 s and 15 s.
const PUT_TRIES: usize = 3;
const PUT_RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(15)];

/// A rebase landing requested for this run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RebaseLanding {
    /// Commits the branch holds ahead of the gated base; what must land.
    pub commits: u32,
    /// Print the landed event as a JSON line right after verification.
    pub emit_json: bool,
}

/// One gated commit and the commit it became on the target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LandedCommit {
    pub gated: String,
    pub landed: String,
}

/// What a verified rebase landing produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LandingReport {
    pub landing: &'static str,
    pub pr: u32,
    /// The `origin/<target>` commit the landed commits sit on.
    pub base: String,
    /// The target tip after the landing.
    pub tip: String,
    /// Gated commit to landed commit, oldest first.
    pub landed: Vec<LandedCommit>,
}

pub(super) struct RebaseRequest<'a> {
    pub pr_number: u32,
    pub branch: &'a str,
    pub target_branch: &'a str,
    /// The gated head the PUT is bound to.
    pub head: &'a str,
    pub gated: &'a GatedHead,
    pub landing: &'a RebaseLanding,
}

// ---------------------------------------------------------------------------
// Preflight
// ---------------------------------------------------------------------------

/// Everything `wt merge` knows before it commits or gates.
pub struct Preflight<'a> {
    pub branch: &'a str,
    pub target_branch: &'a str,
    /// Publishing through GitHub: `push_to_origin` on, origin on github.com and
    /// not merging the target into itself.
    pub publish: bool,
    /// Pre-merge gates will run (`verify` on and the commands approved).
    pub gated: bool,
    pub draft: bool,
    pub auto_open_pr_if_missing: bool,
}

/// Refuse a rebase landing that cannot be gated, published and verified.
///
/// Fetches `origin/<target>` first: the project key is read from that commit,
/// never from the working copy or the branch. Returns nothing on success; every
/// failure names what to change and states that nothing was pushed or merged.
pub fn refuse_unless_ready(repo: &Repository, p: &Preflight<'_>) -> anyhow::Result<()> {
    let target = p.target_branch;
    refuse_while_held(repo)?;
    if !p.publish {
        return Err(refusal(
            "it publishes through GitHub, and this merge does not (`push_to_origin` is off, \
origin is not on github.com, or the branch is the target)",
        ));
    }
    if !p.gated {
        return Err(refuse_ungated());
    }
    if repo.current_worktree().is_dirty()? {
        return Err(refuse_dirty(
            "the worktree has uncommitted changes, and wt would commit them with no review; \
commit or stash them first",
        ));
    }
    if p.draft || !p.auto_open_pr_if_missing {
        return Err(refusal(
            "it opens a ready PR of its own, so `[merge] draft` must be off and \
`auto_open_pr_if_missing` on",
        ));
    }
    fetch_origin_branch(repo, target)
        .with_context(|| format!("failed to fetch origin/{target} to read the project config"))?;
    if !project_allows_rebase_landing(repo, target)? {
        return Err(refusal(&format!(
            "{PROJECT_CONFIG_PATH} on origin/{target} does not set `[merge] rebase-landing = true`"
        )));
    }
    if origin_has_branch(repo, p.branch)? {
        return Err(refusal(&format!(
            "origin already holds '{}'; a rebase landing needs a branch name origin has not \
seen (use a fresh name for each attempt)",
            p.branch
        )));
    }
    if !repo_allows_rebase_merge(repo)? {
        return Err(refusal(
            "the GitHub repository does not allow rebase merging (`allow_rebase_merge` is off \
or was not reported)",
        ));
    }
    Ok(())
}

/// Refuse while a hold marker exists. Only the operator removes it, after
/// understanding the landing it records. A marker that cannot be read counts as
/// present. Plain (squash) merges are not stopped.
fn refuse_while_held(repo: &Repository) -> anyhow::Result<()> {
    let path = hold_marker_path(repo);
    match std::fs::read_to_string(&path) {
        Ok(contents) => {
            eprintln!("{}", error_message(contents.trim_end()));
            Err(refusal(&format!(
                "a previous rebase landing did not verify and is on hold ({}); land nothing \
until it is understood, then remove that file yourself",
                path.display()
            )))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(refusal(&format!(
            "the hold marker {} could not be read ({e}); treating it as present",
            path.display()
        ))),
    }
}

/// Refusal for a worktree with uncommitted changes: before the gates, or left by
/// one. Only a commit is gated, never the working copy.
pub fn refuse_dirty(why: &str) -> anyhow::Error {
    refusal(why)
}

/// Refusal for a run whose gates are off or were declined.
pub fn refuse_ungated() -> anyhow::Error {
    refusal("it needs the pre-merge gates, and they are off or were declined (`--no-verify`)")
}

/// Refusal for a run in which no gate command ran.
pub fn refuse_no_gates() -> anyhow::Error {
    refusal(
        "no pre-merge gate ran, so the head it would land is ungated; define a `[pre-merge]` \
command",
    )
}

/// Refusal when a pre-merge gate moved HEAD (committed, reset or rebased).
pub fn refuse_gate_moved_head(before: &str, after: &str) -> anyhow::Error {
    refusal(&format!(
        "a pre-merge gate moved HEAD from {before} to {after}; the commit the gates started on \
is the one that would be reviewed and bound, so make the gates leave history alone"
    ))
}

/// Refusal when `--expect-commits` disagrees with the branch.
pub fn refuse_count(expected: u32, actual: u32) -> anyhow::Error {
    refusal(&format!(
        "--expect-commits {expected}, but the branch holds {actual} commit(s) beyond the target"
    ))
}

/// Refusal when the target moved past the branch's base.
pub fn stale_branch(target: &str) -> anyhow::Error {
    refusal(&format!(
        "origin/{target} is ahead of this branch, and a rebase landing never brings the target \
in (the gates must run on exactly what lands). Rebase the branch onto origin/{target} \
(`git rebase origin/{target}`) and re-run"
    ))
}

fn refusal(why: &str) -> anyhow::Error {
    anyhow!("`--rebase-landing` refused: {why}. Nothing was committed, pushed or merged.")
}

/// Whether the `.config/wt.toml` committed on `origin/<target>` sets
/// `[merge] rebase-landing = true`. A commit without the file says no; a file
/// that cannot be parsed is an error, never a silent no.
pub fn project_allows_rebase_landing(repo: &Repository, target: &str) -> anyhow::Result<bool> {
    // Root-relative object spec: works from any linked worktree.
    let spec = format!("origin/{target}:{PROJECT_CONFIG_PATH}");
    if !repo.run_command_check(&["cat-file", "-e", &spec])? {
        return Ok(false);
    }
    let contents = repo.run_command(&["cat-file", "blob", &spec])?;
    parse_rebase_landing_key(&contents).with_context(|| {
        format!("[merge] could not be read from origin/{target} ({spec}); fix it on the target")
    })
}

fn parse_rebase_landing_key(contents: &str) -> Result<bool, toml::de::Error> {
    #[derive(Deserialize, Default)]
    struct Probe {
        #[serde(default)]
        merge: ProjectMergeConfig,
    }
    Ok(toml::from_str::<Probe>(contents)?.merge.rebase_landing)
}

/// GitHub's `allow_rebase_merge` for this repository. Anything but an explicit
/// `true` (the setting off, or the field missing from the answer) is a no.
fn repo_allows_rebase_merge(repo: &Repository) -> anyhow::Result<bool> {
    let out = gh(
        repo,
        &["api", "repos/:owner/:repo", "--jq", ".allow_rebase_merge"],
    )
    .context("failed to read the repository's merge settings from GitHub")?;
    Ok(out.trim() == "true")
}

/// Fetch `origin/<target>` and resolve it to a sha, once. The ancestry check, the
/// shape check and the recorded base all use this one sha.
pub fn fetch_target_sha(repo: &Repository, target: &str) -> anyhow::Result<String> {
    fetch_origin_branch(repo, target)
        .with_context(|| format!("failed to fetch origin/{target} before publishing"))?;
    rev_parse(repo, &format!("refs/remotes/origin/{target}"))
}

/// Commits the branch holds on top of `base` (the resolved `origin/<target>`),
/// refusing a shape a rebase landing cannot represent: no commits, a merge commit
/// or an empty commit (GitHub drops it, so the landed count would be short).
pub fn check_shape(repo: &Repository, base: &str, target: &str) -> anyhow::Result<u32> {
    let range = format!("{base}..HEAD");
    let all = repo.run_command(&["rev-list", "--reverse", &range])?;
    let shas: Vec<&str> = all.lines().filter(|l| !l.is_empty()).collect();
    if shas.is_empty() {
        return Err(refusal(&format!(
            "the branch holds no commits beyond origin/{target}"
        )));
    }
    for sha in &shas {
        let parents = repo.run_command(&["rev-list", "--parents", "-n", "1", sha])?;
        if parents.split_whitespace().count() > 2 {
            return Err(refusal(&format!(
                "commit {} is a merge commit, and a rebase drops it",
                &sha[..sha.len().min(12)]
            )));
        }
        let changed = repo.run_command(&[
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "-r",
            "--root",
            sha,
        ])?;
        if changed.trim().is_empty() {
            return Err(refusal(&format!(
                "commit {} is empty, and a rebase drops it",
                &sha[..sha.len().min(12)]
            )));
        }
    }
    u32::try_from(shas.len()).context("commit count out of range")
}

/// Stop a run that would squash a PR a rebase landing opened. The marker is in
/// the PR body; the PR is looked up by branch name.
pub fn ensure_pr_not_marked(repo: &Repository, branch: &str) -> anyhow::Result<()> {
    let body = gh(
        repo,
        &[
            "pr",
            "list",
            "--head",
            branch,
            "--state",
            "open",
            "--json",
            "body",
            "--jq",
            ".[0].body",
        ],
    )?;
    if body.lines().any(|l| l.trim() == LANDING_MARKER) {
        return Err(anyhow!(
            "the open PR for '{branch}' was opened for a rebase landing (`{LANDING_MARKER}`); \
squash-merging it would collapse its commits. Re-run with `--rebase-landing` or close the PR. \
Nothing was merged."
        ));
    }
    Ok(())
}

/// Title and body of the PR a rebase landing opens.
pub(super) fn pr_text(
    repo: &Repository,
    branch: &str,
    target_branch: &str,
    commits: u32,
) -> anyhow::Result<(String, String)> {
    let title = if commits == 1 {
        repo.run_command(&["log", "-1", "--format=%s", "HEAD"])?
            .trim()
            .to_string()
    } else {
        format!("Land {commits} commits from {branch}")
    };
    let body = format!(
        "Auto-opened by `wt merge --rebase-landing`. The {commits} commit(s) of `{branch}` will \
land on `{target_branch}` one-for-one by a server-side rebase merge, not collapsed.\n\n\
{LANDING_MARKER}"
    );
    Ok((title, body))
}

// ---------------------------------------------------------------------------
// Landing
// ---------------------------------------------------------------------------

/// Land the PR by rebase merge, bound to the gated head, and verify the result.
///
/// Before the PUT, any refusal or failure abandons the attempt: the PR is closed
/// and the remote branch deleted, and the local branch is left alone. After the
/// PUT, a failure is resolved by asking GitHub whether the PR merged anyway.
pub(super) fn land(repo: &Repository, req: &RebaseRequest<'_>) -> anyhow::Result<LandingReport> {
    let base = req
        .gated
        .base
        .as_deref()
        .ok_or_else(|| anyhow!("the gated head has no recorded base; nothing was merged"))?;

    if let Err(e) = before_put(repo, req, base) {
        return Err(abandon(repo, req, e));
    }
    // Atomic create: a marker that appeared since the preflight (another landing
    // on hold, or one in flight) stops this run, and a marker that cannot be
    // written stops it too. Nothing lands without a record that it may have.
    if let Err(e) = write_pending_marker(repo, req) {
        return Err(abandon(repo, req, e));
    }

    let tip = match put_with_retry(repo, req, base) {
        Ok(tip) => tip,
        Err(put_error) => settle_failed_put(repo, req, base, put_error)?,
    };

    let verification = fetch_origin_branch(repo, req.target_branch)
        .with_context(|| {
            format!(
                "fetching origin/{} after the landing failed, so it cannot be verified",
                req.target_branch
            )
        })
        .map(|()| {
            verify_landing(repo, base, &tip, req.head, req.landing.commits).on_target(
                repo,
                req.target_branch,
                &tip,
            )
        })
        .unwrap_or_else(Verification::unverifiable);

    let report = LandingReport {
        landing: "rebase",
        pr: req.pr_number,
        base: base.to_string(),
        tip: tip.clone(),
        landed: verification.landed.clone(),
    };
    if !verification.passed() {
        return Err(hold(repo, req, &report, &verification));
    }
    eprintln!(
        "{}",
        info_message(format!(
            "Landed {} commit(s) on {} as {}; base and content verified",
            report.landed.len(),
            req.target_branch,
            &tip[..tip.len().min(12)]
        ))
    );

    cleanup(repo, req).map_err(|e| {
        let message = format!(
            "PR #{} landed and verified on {}, but cleanup failed: {e:#}. The commits are on \
{}; remove the remote branch and advance the local {} yourself.",
            req.pr_number, req.target_branch, req.target_branch, req.target_branch
        );
        failure_document(req, Some(&report), true, &message);
        anyhow::Error::from(WorktrunkError::Landing {
            exit_code: EXIT_LANDED_THEN_FAILED,
            message,
        })
    })?;
    Ok(report)
}

/// The PUT failed. Decide, from GitHub's own state, whether the PR landed.
///
/// Merged: continue from its merge commit. Not merged on two reads a delay apart,
/// and `origin/<target>` has not moved to matching commits: abandon. Anything
/// that cannot be established: the outcome is unknown, so nothing is closed.
fn settle_failed_put(
    repo: &Repository,
    req: &RebaseRequest<'_>,
    base: &str,
    put_error: anyhow::Error,
) -> anyhow::Result<String> {
    let continue_from = |tip: String| {
        eprintln!(
            "{}",
            warning_message(format!(
                "The merge request failed ({put_error:#}) but PR #{} is merged; continuing from \
{tip}",
                req.pr_number
            ))
        );
        Ok(tip)
    };
    match merged_tip(repo, req.pr_number) {
        Ok(Some(tip)) => return continue_from(tip),
        Ok(None) => {}
        Err(e) => return Err(unknown_outcome(repo, req, &put_error, &e)),
    }
    // A merge can still be settling when the first read says "not merged".
    std::thread::sleep(retry_delays()[0]);
    match merged_tip(repo, req.pr_number) {
        Ok(Some(tip)) => return continue_from(tip),
        Ok(None) => {}
        Err(e) => return Err(unknown_outcome(repo, req, &put_error, &e)),
    }
    match target_already_holds_landing(repo, req, base) {
        Ok(Some(tip)) => continue_from(tip),
        Ok(None) => {
            let _ = std::fs::remove_file(hold_marker_path(repo));
            Err(abandon(repo, req, put_error))
        }
        Err(e) => Err(unknown_outcome(repo, req, &put_error, &e)),
    }
}

/// The `origin/<target>` tip when it already holds this landing (matching
/// commits on the recorded base), whatever the PR says.
fn target_already_holds_landing(
    repo: &Repository,
    req: &RebaseRequest<'_>,
    base: &str,
) -> anyhow::Result<Option<String>> {
    let tip = fetch_target_sha(repo, req.target_branch)?;
    if tip == base {
        return Ok(None);
    }
    // The target moved. Only a tip that carries exactly this landing is proof of
    // it; anything else (another landing, or ours altered) leaves the outcome
    // unknown, so the caller keeps the marker instead of abandoning.
    let v = verify_landing(repo, base, &tip, req.head, req.landing.commits).on_target(
        repo,
        req.target_branch,
        &tip,
    );
    if v.passed() {
        Ok(Some(tip))
    } else {
        Err(anyhow!(
            "origin/{} moved from {base} to {tip}, and the new tip does not carry this \
landing ({}), so the PR may or may not have landed",
            req.target_branch,
            v.describe().replace('\n', "; ")
        ))
    }
}

/// The PUT failed and GitHub's answer about the PR could not be read: neither
/// merged nor unmerged is known. Writes the marker and exits with its own code.
fn unknown_outcome(
    repo: &Repository,
    req: &RebaseRequest<'_>,
    put_error: &anyhow::Error,
    state_error: &anyhow::Error,
) -> anyhow::Error {
    let path = hold_marker_path(repo);
    let details = format!(
        "rebase landing UNKNOWN\npr: {}\nbranch: {}\ntarget: {}\ngated head: {}\n\
the merge request failed ({put_error:#}) and the PR's state could not be read \
({state_error:#}). The PR may have landed.\n",
        req.pr_number, req.branch, req.target_branch, req.head
    );
    let marker_note = match std::fs::write(&path, &details) {
        Ok(()) => format!("Hold marker written to {}.", path.display()),
        Err(e) => format!("Could not write the hold marker {}: {e}.", path.display()),
    };
    let message = format!(
        "UNKNOWN: the merge request for PR #{} failed ({put_error:#}) and its state could not be \
read afterwards ({state_error:#}). The PR may have landed on {}. wt did not close it or delete \
the branch. Check the PR on GitHub, and land nothing else until it is known. {marker_note}",
        req.pr_number, req.target_branch
    );
    eprintln!("{}", error_message(&message));
    failure_document(req, None, false, &message);
    anyhow::Error::from(WorktrunkError::Landing {
        exit_code: EXIT_LANDING_UNKNOWN,
        message,
    })
}

/// With `--format json`, the one JSON document for a landing that did not end
/// well; the success document is printed by `wt merge` itself.
fn failure_document(
    req: &RebaseRequest<'_>,
    report: Option<&LandingReport>,
    verified: bool,
    error: &str,
) {
    if !req.landing.emit_json {
        return;
    }
    println!(
        "{}",
        serde_json::json!({
            "landing": "rebase",
            "pr": req.pr_number,
            "base": report.map(|r| r.base.as_str()),
            "tip": report.map(|r| r.tip.as_str()),
            "landed": report.map(|r| r.landed.clone()).unwrap_or_default(),
            "verified": verified,
            "error": error,
        })
    );
}

/// Checks that must hold right before the PUT.
fn before_put(repo: &Repository, req: &RebaseRequest<'_>, base: &str) -> anyhow::Result<()> {
    ensure_no_foreign_commits_at(
        repo,
        req.branch,
        StopPoint::AfterPush {
            pr_number: req.pr_number,
        },
    )?;
    ensure_tree_is_gated(repo, req.head, req.gated)?;
    post_premerge_status(repo, req.head, req.gated)?;
    // Last, so nothing slow sits between this read and the PUT.
    ensure_base_unmoved(repo, req.target_branch, base)
}

/// Re-fetch `origin/<target>` and refuse if it is no longer the base the gates
/// ran on. Runs before the first PUT and again before every retry.
fn ensure_base_unmoved(repo: &Repository, target_branch: &str, base: &str) -> anyhow::Result<()> {
    fetch_origin_branch(repo, target_branch)?;
    let current = rev_parse(repo, &format!("origin/{target_branch}"))?;
    if current != base {
        return Err(anyhow!(
            "origin/{target_branch} moved from {base} to {current} since the gates ran on it; \
the commits would land on a base no gate saw. Re-run `wt merge --rebase-landing`"
        ));
    }
    Ok(())
}

/// Close the PR and delete the remote branch after a failed attempt, keeping the
/// local branch. Returns the cause with the outcome added.
fn abandon(repo: &Repository, req: &RebaseRequest<'_>, cause: anyhow::Error) -> anyhow::Error {
    let closed = gh(
        repo,
        &[
            "pr",
            "close",
            &req.pr_number.to_string(),
            "--comment",
            "Closed by `wt merge --rebase-landing`: the landing was abandoned before merging.",
        ],
    );
    let deleted = delete_remote_branch_if_at(repo, req.branch, req.head);
    let mut outcome = match (&closed, &deleted) {
        (Ok(_), Ok(())) => format!(
            "Nothing was merged: PR #{} was closed and the remote branch deleted.",
            req.pr_number
        ),
        _ => format!(
            "Nothing was merged, but cleanup was incomplete (close PR #{}: {}; delete remote \
branch: {}).",
            req.pr_number,
            closed
                .as_ref()
                .map_or_else(|e| format!("{e:#}"), |_| "done".into()),
            deleted
                .as_ref()
                .map_or_else(|e| format!("{e:#}"), |()| "done".into()),
        ),
    };
    outcome.push_str(&format!(
        " The local branch '{}' is the surviving copy.",
        req.branch
    ));
    cause.context(outcome)
}

/// A failure after the push but before a PR exists to land (looking one up or
/// opening it failed): delete the remote branch if it is still the pushed head,
/// keep the local branch, and say what is left where.
pub(super) fn abandon_unopened(
    repo: &Repository,
    branch: &str,
    head: &str,
    cause: anyhow::Error,
) -> anyhow::Error {
    let outcome = match delete_remote_branch_if_at(repo, branch, head) {
        Ok(()) => "Nothing was merged: the pushed remote branch was deleted.".to_string(),
        Err(e) => format!(
            "Nothing was merged, but the pushed remote branch '{branch}' is still on origin \
({e:#}); delete it or open the PR yourself."
        ),
    };
    cause.context(format!(
        "{outcome} The local branch '{branch}' is the surviving copy."
    ))
}

/// Map an error from a step after a landing to exit code 4, unless it already
/// carries a landing code. The commits are on the target; only the tail failed.
pub fn after_landing(err: anyhow::Error, pr: u32, target: &str) -> anyhow::Error {
    if matches!(
        err.downcast_ref::<WorktrunkError>(),
        Some(WorktrunkError::Landing { .. })
    ) {
        return err;
    }
    anyhow::Error::from(WorktrunkError::Landing {
        exit_code: EXIT_LANDED_THEN_FAILED,
        message: format!(
            "PR #{pr} landed and verified on {target}, but a later step failed: {err:#}. The \
commits are on {target}; finish the remaining steps yourself."
        ),
    })
}

/// Keep exit codes 3, 4 and 5 for landing outcomes: a gate or hook that fails
/// with one of those codes exits with 1 instead, message unchanged.
pub fn reserve_landing_codes(err: anyhow::Error) -> anyhow::Error {
    if matches!(
        err.downcast_ref::<WorktrunkError>(),
        Some(WorktrunkError::Landing { .. })
    ) {
        return err;
    }
    match worktrunk::git::exit_code(&err) {
        Some(EXIT_VERIFY_FAILED | EXIT_LANDED_THEN_FAILED | EXIT_LANDING_UNKNOWN) => {
            // Context keeps the multi-line message in the error gutter.
            anyhow!("{err:#}").context("A gate or hook failed")
        }
        _ => err,
    }
}

/// Delete the remote branch only while it still points at `head`, so a commit
/// someone pushed to it meanwhile is never lost. A lease failure keeps the branch.
fn delete_remote_branch_if_at(repo: &Repository, branch: &str, head: &str) -> anyhow::Result<()> {
    let lease = format!("--force-with-lease=refs/heads/{branch}:{head}");
    match repo.run_command(&["push", &lease, "origin", &format!(":refs/heads/{branch}")]) {
        Ok(_) => Ok(()),
        Err(e) => {
            let gone = repo
                .run_command(&[
                    "ls-remote",
                    "--heads",
                    "origin",
                    &format!("refs/heads/{branch}"),
                ])
                .is_ok_and(|out| out.trim().is_empty());
            if gone {
                return Ok(());
            }
            Err(anyhow!(
                "the remote branch was kept: it no longer points at {head} or could not be \
deleted ({e:#})"
            ))
        }
    }
}

/// After a verified landing: delete the remote branch and advance the target.
fn cleanup(repo: &Repository, req: &RebaseRequest<'_>) -> anyhow::Result<()> {
    // The pending marker records "a landing may be unverified"; it is verified now.
    let marker = hold_marker_path(repo);
    std::fs::remove_file(&marker)
        .with_context(|| format!("could not remove the pending marker {}", marker.display()))?;
    delete_remote_branch_if_at(repo, req.branch, req.head)?;
    advance_target_branch(repo, req.target_branch)
}

// ---------------------------------------------------------------------------
// The PUT
// ---------------------------------------------------------------------------

/// Arguments for `PUT /repos/{owner}/{repo}/pulls/{n}/merge` with
/// `merge_method=rebase`, bound to `expected_head`. No `commit_title`: a rebase
/// merge keeps the commits' own messages, and a title would only invite GitHub
/// to treat the request as something else. Prints only the resulting sha.
fn rebase_merge_api_args(pr_number: u32, expected_head: &str) -> Vec<String> {
    vec![
        "api".into(),
        "-X".into(),
        "PUT".into(),
        pr_merge_api_path(pr_number),
        "-f".into(),
        "merge_method=rebase".into(),
        "-f".into(),
        format!("sha={expected_head}"),
        "--jq".into(),
        ".sha".into(),
    ]
}

/// Whether a failed PUT may succeed if tried again: GitHub answered 429 or 5xx,
/// or gh never got an HTTP answer (a network failure or timeout). Every other
/// status is a decision, not a hiccup.
fn is_transient(e: &anyhow::Error) -> bool {
    if e.downcast_ref::<GhError>().is_none() {
        return false;
    }
    match gh_http_status(e) {
        Some(status) => status == 429 || status >= 500,
        None => true,
    }
}

fn retry_delays() -> [Duration; 2] {
    match std::env::var(RETRY_DELAY_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(ms) => [Duration::from_millis(ms); 2],
        None => PUT_RETRY_DELAYS,
    }
}

fn put_with_retry(
    repo: &Repository,
    req: &RebaseRequest<'_>,
    base: &str,
) -> anyhow::Result<String> {
    let args = rebase_merge_api_args(req.pr_number, req.head);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let delays = retry_delays();
    for attempt in 0..PUT_TRIES {
        // An earlier attempt may have landed (the answer was lost); the caller
        // then reads the PR's merged state before abandoning anything.
        ensure_base_unmoved(repo, req.target_branch, base)?;
        match gh(repo, &arg_refs) {
            Ok(out) => {
                let tip = out.trim();
                return if is_hex_sha(tip) {
                    Ok(tip.to_string())
                } else {
                    Err(anyhow!(
                        "PR #{} may have been merged but gh returned no commit sha (got {tip:?})",
                        req.pr_number
                    ))
                };
            }
            Err(e) => {
                if attempt + 1 < PUT_TRIES && is_transient(&e) {
                    eprintln!(
                        "{}",
                        warning_message(format!(
                            "Merge request failed ({e:#}); retrying (attempt {} of {PUT_TRIES})",
                            attempt + 2
                        ))
                    );
                    std::thread::sleep(delays.get(attempt).copied().unwrap_or_default());
                    continue;
                }
                if gh_http_status(&e) == Some(409) {
                    return Err(e.context(format!(
                        "PR #{} head moved since wt verified {}; nothing was merged",
                        req.pr_number, req.head
                    )));
                }
                if let Some(refusal) = e
                    .downcast_ref::<GhError>()
                    .and_then(|g| classify_ruleset_refusal(&g.stderr, true))
                {
                    return Err(e.context(refusal.replace("squash-merge", "rebase-merge")));
                }
                return Err(e.context("rebase-merge PUT returned non-success"));
            }
        }
    }
    unreachable!("the last attempt returns")
}

/// The merge commit sha when PR `n` is merged, `None` when it is not.
fn merged_tip(repo: &Repository, pr_number: u32) -> anyhow::Result<Option<String>> {
    let out = gh(
        repo,
        &[
            "api",
            &format!("repos/:owner/:repo/pulls/{pr_number}"),
            "--jq",
            r#""\(.merged) \(.merge_commit_sha)""#,
        ],
    )?;
    parse_merged_state(&out)
}

fn parse_merged_state(out: &str) -> anyhow::Result<Option<String>> {
    let mut words = out.split_whitespace();
    match (words.next(), words.next()) {
        (Some("false"), _) => Ok(None),
        (Some("true"), Some(sha)) if is_hex_sha(sha) => Ok(Some(sha.to_string())),
        _ => Err(anyhow!("unexpected PR state {:?}", out.trim())),
    }
}

// ---------------------------------------------------------------------------
// Verification
// ---------------------------------------------------------------------------

/// The two independent post-landing checks.
#[derive(Debug)]
pub(super) struct Verification {
    /// The landed tip minus N commits is the base wt recorded.
    base: Result<(), String>,
    /// Each landed commit equals the gated commit it replaces.
    content: Result<(), String>,
    landed: Vec<LandedCommit>,
}

impl Verification {
    fn passed(&self) -> bool {
        self.base.is_ok() && self.content.is_ok()
    }

    /// Also require the landed tip to be part of `origin/<target>`.
    fn on_target(mut self, repo: &Repository, target: &str, tip: &str) -> Self {
        if self.base.is_ok() {
            let ancestor = repo
                .run_command_check(&[
                    "merge-base",
                    "--is-ancestor",
                    tip,
                    &format!("refs/remotes/origin/{target}"),
                ])
                .map_err(|e| format!("{e:#}"))
                .and_then(|yes| {
                    yes.then_some(())
                        .ok_or_else(|| format!("the landed tip {tip} is not on origin/{target}"))
                });
            self.base = ancestor;
        }
        self
    }

    fn unverifiable(e: anyhow::Error) -> Self {
        let why = format!("{e:#}");
        Self {
            base: Err(why.clone()),
            content: Err(why),
            landed: Vec::new(),
        }
    }

    fn describe(&self) -> String {
        let line = |name: &str, r: &Result<(), String>| match r {
            Ok(()) => format!("{name}: ok"),
            Err(why) => format!("{name}: MISMATCH: {why}"),
        };
        format!(
            "{}\n{}",
            line("base", &self.base),
            line("content", &self.content)
        )
    }
}

/// Verify a landing against the recorded base and the gated head.
///
/// Both checks always run, so a mismatch reports everything wrong at once.
pub(super) fn verify_landing(
    repo: &Repository,
    base: &str,
    tip: &str,
    gated_head: &str,
    commits: u32,
) -> Verification {
    let base_result = rev_parse(repo, &format!("{tip}~{commits}"))
        .map_err(|e| format!("{e:#}"))
        .and_then(|actual| {
            if actual == base {
                Ok(())
            } else {
                Err(format!(
                    "the landed commits sit on {actual}, but the gates ran on {base}"
                ))
            }
        });

    let gated = list_commits(repo, &format!("{base}..{gated_head}"), None);
    let landed = list_commits(repo, tip, Some(commits));
    let (content, pairs) = match (gated, landed) {
        (Ok(gated), Ok(landed)) => compare_commits(repo, &gated, &landed, commits),
        (Err(e), _) | (_, Err(e)) => (Err(format!("{e:#}")), Vec::new()),
    };
    Verification {
        base: base_result,
        content,
        landed: pairs,
    }
}

/// Commits in `range`, oldest first. With `limit`, the first-parent chain from
/// `range` (a tip) back `limit` commits.
fn list_commits(repo: &Repository, range: &str, limit: Option<u32>) -> anyhow::Result<Vec<String>> {
    let mut args = vec!["rev-list".to_string(), "--reverse".to_string()];
    if let Some(limit) = limit {
        args.push("--first-parent".into());
        args.push(format!("--max-count={limit}"));
    }
    args.push(range.to_string());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = repo.run_command(&refs)?;
    Ok(out
        .lines()
        .map(str::to_string)
        .filter(|l| !l.is_empty())
        .collect())
}

fn compare_commits(
    repo: &Repository,
    gated: &[String],
    landed: &[String],
    commits: u32,
) -> (Result<(), String>, Vec<LandedCommit>) {
    let pairs: Vec<LandedCommit> = gated
        .iter()
        .zip(landed)
        .map(|(g, l)| LandedCommit {
            gated: g.clone(),
            landed: l.clone(),
        })
        .collect();
    let mut problems = Vec::new();
    if gated.len() != commits as usize {
        problems.push(format!(
            "the gated head holds {} commit(s), expected {commits}",
            gated.len()
        ));
    }
    if landed.len() != commits as usize {
        problems.push(format!(
            "the target holds {} landed commit(s), expected {commits}",
            landed.len()
        ));
    }
    for pair in &pairs {
        match (identity(repo, &pair.gated), identity(repo, &pair.landed)) {
            (Ok(g), Ok(l)) => {
                for (what, (a, b)) in [
                    ("tree", (&g.tree, &l.tree)),
                    ("message", (&g.message, &l.message)),
                    ("author", (&g.author, &l.author)),
                    ("author date", (&g.author_date, &l.author_date)),
                ] {
                    if a != b {
                        problems.push(format!(
                            "{} landed as {} with a different {what}",
                            short(&pair.gated),
                            short(&pair.landed)
                        ));
                    }
                }
            }
            (Err(e), _) | (_, Err(e)) => problems.push(format!("{e:#}")),
        }
    }
    let result = if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    };
    (result, pairs)
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// What a landed commit must keep from the gated one. The committer is left out:
/// a rebase makes the committer GitHub.
struct Identity {
    tree: String,
    author: String,
    author_date: String,
    message: String,
}

fn identity(repo: &Repository, sha: &str) -> anyhow::Result<Identity> {
    let out = repo
        .run_command(&[
            "log",
            "-1",
            "--no-show-signature",
            "--date=raw",
            "--format=%T%x00%an <%ae>%x00%ad%x00%B",
            sha,
        ])
        .with_context(|| format!("failed to read commit {sha}"))?;
    let mut fields = out.splitn(4, '\0');
    let mut next = || fields.next().unwrap_or_default().to_string();
    Ok(Identity {
        tree: next(),
        author: next(),
        author_date: next(),
        message: next(),
    })
}

// ---------------------------------------------------------------------------
// Hold marker
// ---------------------------------------------------------------------------

/// Where the hold marker lives for this repository.
pub fn hold_marker_path(repo: &Repository) -> PathBuf {
    repo.git_common_dir().join(HOLD_MARKER_FILE)
}

/// Write the pending marker right before the merge request, atomically: it fails
/// when any marker is already there. Removed when the landing verifies.
fn write_pending_marker(repo: &Repository, req: &RebaseRequest<'_>) -> anyhow::Result<()> {
    use std::io::Write;
    let path = hold_marker_path(repo);
    let text = format!(
        "rebase landing PENDING\npr: {}\nbranch: {}\ntarget: {}\ngated head: {}\n\
Written before the merge request and removed once the landing verifies. If it is still here, \
that run ended during the landing: check PR #{} on GitHub before landing anything else.\n",
        req.pr_number, req.branch, req.target_branch, req.head, req.pr_number
    );
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| {
            refusal(&format!(
                "the hold marker {} could not be created ({e}); a marker is already there or \
the directory is not writable, and nothing lands without one",
                path.display()
            ))
        })?;
    file.write_all(text.as_bytes())
        .with_context(|| format!("could not write the hold marker {}", path.display()))
}

/// Record a landing that did not verify, print it loudly and build the error.
fn hold(
    repo: &Repository,
    req: &RebaseRequest<'_>,
    report: &LandingReport,
    verification: &Verification,
) -> anyhow::Error {
    let path = hold_marker_path(repo);
    let details = format!(
        "rebase landing HOLD\npr: {}\nbranch: {}\ntarget: {}\nrecorded base: {}\nlanded tip: {}\n\
gated head: {}\n{}\n",
        req.pr_number,
        req.branch,
        req.target_branch,
        report.base,
        report.tip,
        req.head,
        verification.describe(),
    );
    let written = std::fs::write(&path, &details);
    let marker_note = match written {
        Ok(()) => format!("Hold marker written to {}.", path.display()),
        Err(e) => format!("Could not write the hold marker {}: {e}.", path.display()),
    };
    let message = format!(
        "HOLD: PR #{} LANDED on {} but did not verify. Land nothing else until this is \
understood.\n{}\n{marker_note} The local branch '{}' is the surviving copy; wt did not delete the \
remote branch or remove the worktree.",
        req.pr_number,
        req.target_branch,
        verification.describe(),
        req.branch,
    );
    eprintln!("{}", error_message(&message));
    failure_document(req, Some(report), false, &message);
    anyhow::Error::from(WorktrunkError::Landing {
        exit_code: EXIT_VERIFY_FAILED,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use worktrunk::testing::TestRepo;

    #[test]
    fn key_defaults_to_off() {
        assert!(!parse_rebase_landing_key("").unwrap());
        assert!(!parse_rebase_landing_key("[merge]\n").unwrap());
        assert!(!parse_rebase_landing_key("[list]\nfull = true\n").unwrap());
    }

    #[test]
    fn key_reads_kebab_case_true_and_false() {
        assert!(parse_rebase_landing_key("[merge]\nrebase-landing = true\n").unwrap());
        assert!(!parse_rebase_landing_key("[merge]\nrebase-landing = false\n").unwrap());
    }

    #[test]
    fn key_rejects_snake_case_spelling_as_unset() {
        // Only the kebab-case key counts; the other spelling is an unknown key.
        assert!(!parse_rebase_landing_key("[merge]\nrebase_landing = true\n").unwrap());
    }

    #[test]
    fn key_with_wrong_type_is_an_error() {
        assert!(parse_rebase_landing_key("[merge]\nrebase-landing = \"yes\"\n").is_err());
    }

    #[test]
    fn put_args_are_bound_to_the_head_and_carry_no_title() {
        let sha = "a".repeat(40);
        let args = rebase_merge_api_args(17, &sha);
        assert_eq!(
            args[..4],
            ["api", "-X", "PUT", "repos/:owner/:repo/pulls/17/merge"]
        );
        assert!(args.contains(&"merge_method=rebase".to_string()));
        assert!(args.contains(&format!("sha={sha}")));
        assert!(!args.iter().any(|a| a.contains("commit_title")));
        assert!(!args.iter().any(|a| a.contains("commit_message")));
        assert_eq!(args[args.len() - 2..], ["--jq", ".sha"]);
    }

    fn gh_error(stderr: &str) -> anyhow::Error {
        GhError {
            args: "[]".into(),
            stderr: stderr.into(),
        }
        .into()
    }

    #[test]
    fn transient_errors_are_server_errors_rate_limits_and_no_answer() {
        assert!(is_transient(&gh_error("gh: Bad Gateway (HTTP 502)")));
        assert!(is_transient(&gh_error(
            "gh: Service Unavailable (HTTP 503)"
        )));
        assert!(is_transient(&gh_error("gh: rate limited (HTTP 429)")));
        assert!(is_transient(&gh_error(
            "error connecting to api.github.com"
        )));
    }

    #[test]
    fn decisions_are_not_transient() {
        assert!(!is_transient(&gh_error(
            "gh: Head branch was modified (HTTP 409)"
        )));
        assert!(!is_transient(&gh_error("gh: not mergeable (HTTP 405)")));
        assert!(!is_transient(&gh_error("gh: Validation Failed (HTTP 422)")));
        assert!(!is_transient(&anyhow!("failed to spawn gh")));
    }

    #[test]
    fn merged_state_parses_all_three_answers() {
        let sha = "b".repeat(40);
        assert_eq!(
            parse_merged_state(&format!("true {sha}\n")).unwrap(),
            Some(sha)
        );
        assert_eq!(parse_merged_state("false null\n").unwrap(), None);
        assert!(parse_merged_state("true null\n").is_err());
        assert!(parse_merged_state("").is_err());
    }

    /// A repo whose `main` holds a base commit, and a `gated` commit chain of
    /// two on `feature`; returns (repo, base, gated head, worktree path).
    fn gated_chain() -> (TestRepo, String, String) {
        let mut t = TestRepo::standard();
        let wt = t.add_worktree_with_commit("feature", "a.txt", "1", "add a");
        t.commit_in_worktree(&wt, "b.txt", "2", "add b\n\nbody line");
        let repo = Repository::at(&wt).unwrap();
        let head = rev_parse(&repo, "HEAD").unwrap();
        let base = rev_parse(&repo, "main").unwrap();
        (t, base, head)
    }

    /// Replay `feature`'s commits onto `main` the way a rebase merge does:
    /// same trees, messages, authors and author dates; new committer.
    fn replay_onto_main(t: &TestRepo, base: &str, head: &str) -> String {
        let repo = Repository::at(t.root_path()).unwrap();
        repo.run_command(&["checkout", "-q", "--detach", base])
            .unwrap();
        repo.run_command(&["cherry-pick", &format!("{base}..{head}")])
            .unwrap();
        rev_parse(&repo, "HEAD").unwrap()
    }

    #[test]
    fn verify_accepts_a_faithful_rebase() {
        let (t, base, head) = gated_chain();
        let tip = replay_onto_main(&t, &base, &head);
        let repo = Repository::at(t.root_path()).unwrap();
        let v = verify_landing(&repo, &base, &tip, &head, 2);
        assert!(v.passed(), "{}", v.describe());
        assert_eq!(v.landed.len(), 2);
        assert_eq!(v.landed[1].landed, tip);
        assert_eq!(v.landed[1].gated, head);
    }

    #[test]
    fn verify_reports_a_base_mismatch_and_still_checks_content() {
        let (t, base, head) = gated_chain();
        // The target gained a commit between gating and landing.
        let repo = Repository::at(t.root_path()).unwrap();
        repo.run_command(&["checkout", "-q", "--detach", &base])
            .unwrap();
        std::fs::write(t.root_path().join("other.txt"), "x").unwrap();
        repo.run_command(&["add", "other.txt"]).unwrap();
        repo.run_command(&["commit", "-q", "-m", "moved"]).unwrap();
        repo.run_command(&["cherry-pick", &format!("{base}..{head}")])
            .unwrap();
        let tip = rev_parse(&repo, "HEAD").unwrap();
        let v = verify_landing(&repo, &base, &tip, &head, 2);
        assert!(v.base.is_err());
        // The trees now include other.txt, so the content check fails too.
        assert!(v.content.is_err());
        assert!(!v.passed());
        let text = v.describe();
        assert!(text.contains("base: MISMATCH") && text.contains("content: MISMATCH"));
    }

    #[test]
    fn verify_reports_a_content_mismatch_with_the_base_intact() {
        let (t, base, head) = gated_chain();
        let repo = Repository::at(t.root_path()).unwrap();
        repo.run_command(&["checkout", "-q", "--detach", &base])
            .unwrap();
        repo.run_command(&["cherry-pick", &format!("{base}..{head}")])
            .unwrap();
        // Reword the newest landed commit.
        repo.run_command(&["commit", "-q", "--amend", "-m", "reworded"])
            .unwrap();
        let tip = rev_parse(&repo, "HEAD").unwrap();
        let v = verify_landing(&repo, &base, &tip, &head, 2);
        assert!(v.base.is_ok(), "{}", v.describe());
        let why = v.content.unwrap_err();
        assert!(why.contains("different message"), "{why}");
    }

    #[test]
    fn verify_reports_a_short_landing() {
        let (t, base, head) = gated_chain();
        let repo = Repository::at(t.root_path()).unwrap();
        repo.run_command(&["checkout", "-q", "--detach", &base])
            .unwrap();
        // Only the first commit landed.
        let first = repo
            .run_command(&["rev-list", "--reverse", &format!("{base}..{head}")])
            .unwrap();
        let first = first.lines().next().unwrap().to_string();
        repo.run_command(&["cherry-pick", &first]).unwrap();
        let tip = rev_parse(&repo, "HEAD").unwrap();
        let v = verify_landing(&repo, &base, &tip, &head, 2);
        assert!(!v.passed());
    }

    #[test]
    fn check_shape_counts_plain_commits() {
        let mut t = TestRepo::standard();
        t.setup_remote("main");
        let wt = t.add_worktree_with_commit("feature", "a.txt", "1", "add a");
        t.commit_in_worktree(&wt, "b.txt", "2", "add b");
        let repo = Repository::at(&wt).unwrap();
        repo.run_command(&[
            "fetch",
            "origin",
            "+refs/heads/main:refs/remotes/origin/main",
        ])
        .unwrap();
        assert_eq!(
            check_shape(&repo, &rev_parse(&repo, "origin/main").unwrap(), "main").unwrap(),
            2
        );
    }

    #[test]
    fn check_shape_refuses_no_commits_merge_commits_and_empty_commits() {
        let mut t = TestRepo::standard();
        t.setup_remote("main");
        let wt = t.add_worktree("feature");
        let repo = Repository::at(&wt).unwrap();
        repo.run_command(&[
            "fetch",
            "origin",
            "+refs/heads/main:refs/remotes/origin/main",
        ])
        .unwrap();
        let none =
            check_shape(&repo, &rev_parse(&repo, "origin/main").unwrap(), "main").unwrap_err();
        assert!(format!("{none}").contains("no commits"), "{none}");

        t.run_git_in(&wt, &["commit", "--allow-empty", "-m", "empty"]);
        let empty =
            check_shape(&repo, &rev_parse(&repo, "origin/main").unwrap(), "main").unwrap_err();
        assert!(format!("{empty}").contains("is empty"), "{empty}");

        t.run_git_in(&wt, &["reset", "-q", "--hard", "origin/main"]);
        t.commit_in_worktree(&wt, "a.txt", "1", "add a");
        t.run_git_in(&wt, &["checkout", "-q", "-b", "side", "origin/main"]);
        t.commit_in_worktree(&wt, "s.txt", "s", "side");
        t.run_git_in(&wt, &["checkout", "-q", "feature"]);
        t.run_git_in(&wt, &["merge", "--no-ff", "-m", "merge side", "side"]);
        let merge =
            check_shape(&repo, &rev_parse(&repo, "origin/main").unwrap(), "main").unwrap_err();
        assert!(format!("{merge}").contains("merge commit"), "{merge}");
    }

    #[test]
    fn project_key_is_read_from_the_fetched_target_commit_not_the_working_copy() {
        let mut t = TestRepo::standard();
        t.setup_remote("main");
        let wt = t.add_worktree("feature");
        let repo = Repository::at(&wt).unwrap();
        // The working copy turns the key on; origin/main does not know it.
        std::fs::create_dir_all(wt.join(".config")).unwrap();
        std::fs::write(
            wt.join(PROJECT_CONFIG_PATH),
            "[merge]\nrebase-landing = true\n",
        )
        .unwrap();
        t.run_git_in(&wt, &["add", "-A"]);
        t.run_git_in(&wt, &["commit", "-m", "enable it on the branch"]);
        fetch_origin_branch(&repo, "main").unwrap();
        assert!(!project_allows_rebase_landing(&repo, "main").unwrap());
    }

    #[test]
    fn project_key_true_on_the_target_commit_is_honoured() {
        let mut t = TestRepo::standard();
        std::fs::create_dir_all(t.root_path().join(".config")).unwrap();
        std::fs::write(
            t.root_path().join(PROJECT_CONFIG_PATH),
            "[merge]\nrebase-landing = true\n",
        )
        .unwrap();
        t.run_git(&["add", "-A"]);
        t.run_git(&["commit", "-m", "enable rebase landing"]);
        t.setup_remote("main");
        t.run_git(&["push", "origin", "main"]);
        let repo = Repository::at(t.root_path()).unwrap();
        fetch_origin_branch(&repo, "main").unwrap();
        assert!(project_allows_rebase_landing(&repo, "main").unwrap());
    }

    #[test]
    fn hold_marker_lives_under_the_git_dir() {
        let t = TestRepo::standard();
        let repo = Repository::at(t.root_path()).unwrap();
        let path = hold_marker_path(&repo);
        assert!(path.ends_with(HOLD_MARKER_FILE));
        assert!(path.starts_with(repo.git_common_dir()));
    }
}
