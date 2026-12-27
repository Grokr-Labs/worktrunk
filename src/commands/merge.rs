use anyhow::Context;
use worktrunk::HookType;
use worktrunk::config::{Approvals, UserConfig};
use worktrunk::git::Repository;
use worktrunk::styling::{eprintln, info_message, warning_message};

use super::command_approval::approve_command_batch;
use super::command_executor::CommandContext;
use super::command_executor::FailureStrategy;
use super::commit::CommitOptions;
use super::context::CommandEnv;
use super::hooks::{
    HookSource, execute_hook_selected, prepare_background_hooks, spawn_hook_pipeline,
};
use super::merge_regate::GateLedger;
use super::project_config::{ApprovableCommand, collect_commands_for_hooks};
use super::repository_ext::{
    RepositoryCliExt, check_not_default_branch, compute_integration_reason, is_primary_worktree,
};
use super::worktree::{
    GatedHead, LandingReport, MergeOperations, ReconcileOutcome, RemoveResult, ensure_gh_auth,
    ensure_no_foreign_commits, fetch_origin_branch, handle_no_ff_merge, handle_push,
    origin_has_branch, path_mismatch, rebase_landing, reconcile_and_push, reconcile_and_push_with,
};
use worktrunk::git::BranchDeletionMode;

/// Options for the merge command
///
/// All boolean fields are optional CLI overrides. If None, the effective config
/// (project-specific merged with global) is used. If that's also None, defaults apply.
pub struct MergeOptions<'a> {
    pub target: Option<&'a str>,
    /// CLI override for squash. None = use effective config default.
    pub squash: Option<bool>,
    /// CLI override for commit. None = use effective config default.
    pub commit: Option<bool>,
    /// CLI override for rebase. None = use effective config default.
    pub rebase: Option<bool>,
    /// CLI override for remove. None = use effective config default.
    pub remove: Option<bool>,
    /// CLI override for ff. None = use effective config default.
    pub ff: Option<bool>,
    /// CLI override for verify. None = use effective config default.
    pub verify: Option<bool>,
    pub yes: bool,
    /// CLI override for stage mode. None = use effective config default.
    pub stage: Option<super::commit::StageMode>,
    /// Skip the pre-squash `git fetch <remote> <target>`. The squash anchor still
    /// resolves to the existing remote-tracking ref; the user must trust that the
    /// cached `refs/remotes/<remote>/<target>` is current.
    pub no_fetch: bool,
    /// `--rebase-landing`: land the branch's commits one-for-one through GitHub's
    /// rebase merge instead of squashing them.
    pub rebase_landing: bool,
    /// `--expect-commits N`: refuse unless exactly N commits would land.
    pub expect_commits: Option<u32>,
    /// Output format (text or json).
    pub format: crate::cli::SwitchFormat,
}

/// Collect all commands that will be executed during merge.
///
/// Returns (commands, project_identifier) for batch approval.
fn collect_merge_commands(
    repo: &Repository,
    commit: bool,
    verify: bool,
    will_remove: bool,
    squash_enabled: bool,
) -> anyhow::Result<(Vec<ApprovableCommand>, String)> {
    let mut all_commands = Vec::new();
    let project_config = match repo.load_project_config()? {
        Some(cfg) => cfg,
        None => return Ok((all_commands, repo.project_identifier()?)),
    };

    let mut hooks = Vec::new();

    // Pre-commit hooks run when a commit will actually be created
    let will_create_commit = repo.current_worktree().is_dirty()? || squash_enabled;
    if commit && verify && will_create_commit {
        hooks.push(HookType::PreCommit);
        hooks.push(HookType::PostCommit);
    }

    if verify {
        hooks.push(HookType::PreMerge);
        hooks.push(HookType::PostMerge);
        if will_remove {
            hooks.push(HookType::PreRemove);
            hooks.push(HookType::PostRemove);
            hooks.push(HookType::PostSwitch);
        }
    }

    all_commands.extend(collect_commands_for_hooks(&project_config, &hooks));

    let project_id = repo.project_identifier()?;
    Ok((all_commands, project_id))
}

pub fn handle_merge(opts: MergeOptions<'_>) -> anyhow::Result<()> {
    let rebase_landing = opts.rebase_landing;
    let result = merge_branch(opts);
    if rebase_landing {
        // Exit codes 3, 4 and 5 belong to landing outcomes: a gate or hook that
        // fails with one of them exits 1 instead.
        return result.map_err(rebase_landing::reserve_landing_codes);
    }
    result
}

fn merge_branch(opts: MergeOptions<'_>) -> anyhow::Result<()> {
    let json_mode = opts.format == crate::cli::SwitchFormat::Json;
    let MergeOptions {
        target,
        squash: squash_opt,
        commit: commit_opt,
        rebase: rebase_opt,
        remove: remove_opt,
        ff: ff_opt,
        verify: verify_opt,
        yes,
        stage,
        no_fetch,
        rebase_landing,
        expect_commits,
        ..
    } = opts;

    // Load config once, run LLM setup prompt if committing, then reuse config
    let mut config = UserConfig::load().context("Failed to load config")?;
    if commit_opt.unwrap_or(true) {
        // One-time LLM setup prompt (errors logged internally; don't block merge)
        let _ = crate::output::prompt_commit_generation(&mut config);
    }

    let env = CommandEnv::for_action(config)?;
    let repo = &env.repo;
    let config = &env.config;
    // Merge requires being on a branch (can't merge from detached HEAD)
    let current_branch = env.require_branch("merge")?.to_string();

    // Get effective settings (project-specific merged with global, defaults applied)
    let resolved = env.resolved();

    // CLI flags override config values
    let squash = squash_opt.unwrap_or(resolved.merge.squash());
    let commit = commit_opt.unwrap_or(resolved.merge.commit());
    let rebase = rebase_opt.unwrap_or(resolved.merge.rebase());
    let remove = remove_opt.unwrap_or(resolved.merge.remove());
    let ff = ff_opt.unwrap_or(resolved.merge.ff());
    let verify = verify_opt.unwrap_or(resolved.merge.verify());
    let stage_mode = stage.unwrap_or(resolved.commit.stage());

    // Cache current worktree for multiple queries
    let current_wt = repo.current_worktree();

    // Validate --no-commit: requires clean working tree
    if !commit && current_wt.is_dirty()? {
        return Err(worktrunk::git::GitError::UncommittedChanges {
            action: Some("merge with --no-commit".into()),
            branch: Some(current_branch),
            force_hint: false,
        }
        .into());
    }

    // Get and validate target branch (must be a branch since we're updating it)
    let target_branch = repo.require_target_branch(target)?;
    // Worktree for target is optional: if present we use it for safety checks and as destination.
    let target_worktree_path = repo.worktree_for_branch(&target_branch)?;

    // Quick check for command approval: will removal be attempted?
    // The authoritative guard is prepare_merge_removal (shared with wt remove),
    // but we need a lightweight answer here to decide whether to include
    // pre-remove/post-remove hooks in the batch approval prompt.
    let on_target = current_branch == target_branch;
    let remove_requested = remove && !on_target;

    // Publishing: wt pushes the branch, opens or reuses a PR and has GitHub
    // squash-merge it. Default on when origin is on github.com, for humans and
    // agents alike; `[merge] push_to_origin = false` opts out. Merging the target
    // branch into itself has nothing to publish.
    //
    // On this path the provider squash-merges the PR branch onto target, so a
    // LOCAL squash only rewrites history and creates a divergence the provider
    // would then merge stale (BRW-D4W7JL / BRW-GMDDRC). It is disabled; the
    // squash MESSAGE is generated separately and handed to the provider.
    // --no-commit also implies --no-squash.
    let publish = resolved.merge.push_to_origin(repo.origin_on_github_com()) && !on_target;
    if publish {
        // Before approvals, commits and gates: a missing login must not cost a gate run.
        ensure_gh_auth(repo)?;
    }
    if rebase_landing {
        // Every refusal that needs no gate result comes before approvals, the
        // auto-commit, the gates and the push.
        rebase_landing::refuse_unless_ready(
            repo,
            &rebase_landing::Preflight {
                branch: &current_branch,
                target_branch: &target_branch,
                publish,
                gated: verify,
                draft: resolved.merge.draft(),
                auto_open_pr_if_missing: resolved.merge.auto_open_pr_if_missing(),
            },
        )?;
    } else if publish && origin_has_branch(repo, &current_branch)? {
        // A PR a rebase landing opened must not be squashed by a plain run.
        rebase_landing::ensure_pr_not_marked(repo, &current_branch)?;
    }
    let squash_enabled = squash && commit && !publish;

    // Collect and approve all commands upfront for batch permission request
    let (all_commands, project_id) =
        collect_merge_commands(repo, commit, verify, remove_requested, squash_enabled)?;

    // Approve all commands in a single batch (shows templates, not expanded values)
    let approvals = Approvals::load().context("Failed to load approvals")?;
    let approved = approve_command_batch(&all_commands, &project_id, &approvals, yes, false)?;

    // If commands were declined, skip hooks but continue with merge
    // Shadow verify to gate all subsequent hook execution on approval
    let verify = if !approved {
        eprintln!("{}", info_message("Commands declined, continuing merge"));
        false
    } else {
        verify
    };
    if rebase_landing && !verify {
        return Err(rebase_landing::refuse_ungated());
    }

    // Handle uncommitted changes (skip if --no-commit) - track whether commit occurred
    let committed = if commit && current_wt.is_dirty()? {
        if rebase_landing {
            // Only a commit is gated and landed: wt never commits for this path.
            return Err(rebase_landing::refuse_dirty(
                "the worktree has uncommitted changes, and wt would commit them with no review",
            ));
        }
        if squash_enabled {
            false // Squash path handles staging and committing
        } else {
            let ctx = env.context(yes);
            let mut options = CommitOptions::new(&ctx);
            options.target_branch = Some(&target_branch);
            options.verify = verify;
            options.stage_mode = stage_mode;
            options.warn_about_untracked = stage_mode == super::commit::StageMode::All;
            options.show_no_squash_note = true;

            options.commit()?;
            true // Committed directly
        }
    } else {
        false // No dirty changes or --no-commit
    };

    // Squash commits if enabled - track whether squashing occurred
    let squashed = if squash_enabled {
        matches!(
            super::step_commands::handle_squash(
                Some(&target_branch),
                yes,
                verify,
                Some(stage_mode),
                no_fetch,
            )?,
            super::step_commands::SquashResult::Squashed
        )
    } else {
        false
    };

    // Rebase onto target - track whether rebasing occurred.
    // Skipped when publishing: the provider merges onto the latest target. The
    // base-moved check below rebases onto origin/<target> only when it moved.
    let mut rebased = if publish {
        false
    } else if rebase {
        // Auto-rebase onto target
        matches!(
            super::step_commands::handle_rebase(Some(&target_branch))?,
            super::step_commands::RebaseResult::Rebased
        )
    } else {
        // --no-rebase: verify already rebased, fail if not
        if !repo.is_rebased_onto(&target_branch)? {
            return Err(worktrunk::git::GitError::NotRebased { target_branch }.into());
        }
        false // Already rebased, no rebase occurred
    };

    // Target worktree path for template variables (pre-merge and post-merge hooks).
    // Computed once here so all hook sites can reference it.
    let target_wt_path_str = target_worktree_path
        .as_deref()
        .map(|p| worktrunk::path::to_posix_path(&p.to_string_lossy()));

    // Pre-merge checks run BEFORE the irreversible merge so they actually gate it.
    // Previously these ran after reconcile_and_push — i.e. after the provider had
    // already squash-merged, too late to gate — and the old reconcile short-circuit
    // skipped them entirely (BRW-XZZCYC). Validates the final squashed/rebased state.
    //
    // When publishing, the gates must run on a head that contains origin's current
    // target: the provider squash-merges onto it, and wt never merges a combination
    // the gates did not run on. A stale base is brought in before the first run; a
    // target that moves while the gates run is brought in and the gates re-run.
    // wt never folds in commits someone else pushed to origin/<branch>: before
    // bringing the target in, before every gate run and again inside reconciliation
    // (right before the status is posted) it stops, names those commits and tells
    // the user to pull.
    if publish && !verify {
        eprintln!(
            "{}",
            warning_message(
                "Pre-merge gates did not run; wt/pre-merge status will not be posted, so a \
ruleset requiring it will refuse the merge"
            )
        );
    }
    let mut ledger = None;
    if verify {
        ledger = Some(GateLedger::load(repo)?);
    }
    if publish && !origin_target_is_current(repo, &target_branch)? {
        if rebase_landing {
            return Err(rebase_landing::stale_branch(&target_branch));
        }
        rebased |= bring_in_origin_target(repo, &current_branch, &target_branch, rebase)?;
    }
    // Remote reconciliation: push the feature branch to origin and let the
    // provider squash-merge it.
    //
    // When taken, the provider has already merged the feature into the target, so
    // the redundant local-merge step is skipped — but worktree cleanup and
    // post-merge hooks below STILL run (BRW-XZZCYC). Only an OpenedDraftPr
    // short-circuits, because no merge happened.
    let mut gated: Option<GatedHead> = None;
    let mut landing_report: Option<LandingReport> = None;
    let mut attempt = 1;
    let outcome = loop {
        if publish {
            ensure_no_foreign_commits(repo, &current_branch)?;
        }
        if let Some(ledger) = ledger.as_mut() {
            // The base is read before the gates: a gate may fetch, and a base read
            // after would under-report what the next pass brought in.
            let base = if publish {
                gated_base(repo, &target_branch)
            } else {
                None
            };
            // Declarations come from the gated target commit, never the branch;
            // a malformed table stops the merge before the gates run, or before
            // anything is pushed when the target changes mid-merge.
            for warning in ledger.load_declarations(repo, &target_branch, base.as_deref())? {
                eprintln!("{}", warning_message(warning));
            }
            let head = repo.run_command(&["rev-parse", "HEAD"])?;
            let head = head.trim();
            let plan = ledger.plan(repo, base.as_deref(), head);
            if let Some(summary) = plan.summary() {
                eprintln!("{}", info_message(summary));
            }
            let ran = run_pre_merge_gates(
                &env.context(yes),
                &target_branch,
                target_wt_path_str.as_deref(),
                &|source, name| plan.keeps(source, name),
            )?;
            let gated_head = GatedHead::at_head(repo, ran)?.with_carried(plan.skipped_count());
            if rebase_landing && gated_head.commit != head {
                // The status and the PUT bind to the commit the gates started on;
                // a gate that commits would land something nobody reviewed.
                return Err(rebase_landing::refuse_gate_moved_head(
                    head,
                    &gated_head.commit,
                ));
            }
            // Record the head the gates ran on, not the one after them: a gate may
            // commit, and the next pass must see that commit as a change.
            ledger.record(&plan, base.as_deref(), head);
            gated = Some(gated_head);
        }
        if !publish {
            break None;
        }
        if rebase_landing {
            // The queue may have advanced the target while the gates ran: refuse
            // instead of bringing it in, so what lands is what was gated. The
            // target is resolved once; every check below uses that sha.
            let base = rebase_landing::fetch_target_sha(repo, &target_branch)?;
            let (gated_head, request) = rebase_landing_request(
                repo,
                &target_branch,
                &base,
                expect_commits,
                gated.as_ref(),
                json_mode,
            )?;
            gated = Some(gated_head);
            let (outcome, report) = reconcile_and_push_with(
                repo,
                &current_branch,
                &target_branch,
                resolved.merge.auto_open_pr_if_missing(),
                resolved.merge.draft(),
                None,
                gated.as_ref(),
                Some(&request),
            )?;
            landing_report = report;
            break Some(outcome);
        }
        let target_current = origin_target_is_current(repo, &target_branch)?;
        if target_current {
            // The message becomes the PR title/body and the provider's squash
            // commit message. It is generated here, once, because only now is
            // origin/<target> fetched and contained in HEAD: measured against the
            // local target (possibly stale) it would also summarize every commit
            // that landed on origin since, which is not this branch's work.
            let squash_message = provider_squash_message(
                repo,
                &current_branch,
                &target_branch,
                &resolved.commit_generation,
            )?;
            break Some(reconcile_and_push(
                repo,
                &current_branch,
                &target_branch,
                resolved.merge.auto_open_pr_if_missing(),
                resolved.merge.draft(),
                squash_message.as_deref(),
                gated.as_ref(),
            )?);
        }
        if attempt >= MAX_BASE_ATTEMPTS {
            return Err(anyhow::anyhow!(
                "origin/{target_branch} kept moving: it advanced after each of {attempt} attempts \
to gate this branch against it. Nothing was pushed or merged. Re-run `wt merge` once \
origin/{target_branch} settles."
            ));
        }
        attempt += 1;
        rebased |= bring_in_origin_target(repo, &current_branch, &target_branch, rebase)?;
    };
    let mut remote_merged = false;
    if let Some(outcome) = outcome {
        eprintln!(
            "{}",
            info_message(format!("Remote reconciliation: {outcome:?}"))
        );
        if let ReconcileOutcome::OpenedDraftPr { pr_number } = &outcome {
            eprintln!(
                "{}",
                info_message(format!(
                    "Opened draft PR #{pr_number}; merge skipped. Mark it ready for review then re-run `wt merge` to land it."
                ))
            );
            return Ok(());
        }
        let landed_by = if landing_report.is_some() {
            "rebase-merge"
        } else {
            "squash-merge"
        };
        eprintln!(
            "{}",
            info_message(format!(
                "Provider completed the {landed_by}; skipping the redundant local merge."
            ))
        );
        if let Some(pr_number) = squash_pr_number(&outcome) {
            emit_post_merge_summary(repo, &target_branch, pr_number);
        }
        remote_merged = true;
    }

    // Everything after a rebase landing runs inside `finish`: the commits are on
    // the target by then, so any error maps to exit code 4 with the landing's
    // report still printed in `--format json`.
    let finish = || -> anyhow::Result<()> {
        // Merge to target branch — skipped when the provider already merged it above.
        if !remote_merged {
            let operations = Some(MergeOperations {
                committed,
                squashed,
                rebased,
            });
            if !ff {
                // Create a merge commit on the target branch via commit-tree + update-ref
                handle_no_ff_merge(Some(&target_branch), operations, &current_branch)?;
            } else {
                // Fast-forward push to target branch
                handle_push(Some(&target_branch), "Merged to", operations)?;
            }
        }

        // Destination: prefer the target branch's worktree; fall back to home path.
        let destination_path = match target_worktree_path {
            Some(path) => path,
            None => repo.home_path()?,
        };

        // Capture feature worktree identity BEFORE removal for post-merge template vars.
        // After removal the feature worktree is gone, but post-merge hooks need to
        // reference it as the Active identity (branch, worktree_path, commit).
        let feature_path_str = worktrunk::path::to_posix_path(&env.worktree_path.to_string_lossy());
        let feature_name = env
            .worktree_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();
        let feature_commit = repo
            .current_worktree()
            .run_command(&["rev-parse", "HEAD"])
            .ok()
            .map(|s| s.trim().to_string());
        let feature_short_commit = feature_commit
            .as_ref()
            .filter(|c| c.len() >= 7)
            .map(|c| c[..7].to_string());

        // Finish worktree unless removal is disabled or blocked.
        // Guards are shared with `wt remove`: is_primary_worktree (Phase 2) and
        // check_not_default_branch (Phase 3) are the same helpers both paths use.
        let removed = if !remove {
            eprintln!("{}", info_message("Worktree preserved (--no-remove)"));
            false
        } else if on_target {
            eprintln!(
                "{}",
                info_message("Worktree preserved (already on target branch)")
            );
            false
        } else if is_primary_worktree(repo)? {
            eprintln!("{}", info_message("Worktree preserved (primary worktree)"));
            false
        } else {
            // Phase 3: reject removing default branch (merge always uses SafeDelete).
            check_not_default_branch(repo, &current_branch, &BranchDeletionMode::SafeDelete)?;

            let current_wt = repo.current_worktree();
            current_wt.ensure_clean("remove worktree after merge", Some(&current_branch), false)?;

            let worktree_root = current_wt.root()?;
            let (integration_reason, _) = compute_integration_reason(
                repo,
                Some(&current_branch),
                Some(&target_branch),
                BranchDeletionMode::SafeDelete,
            );
            let expected_path = path_mismatch(repo, &current_branch, &worktree_root, config);

            let remove_result = RemoveResult::RemovedWorktree {
                main_path: destination_path.clone(),
                worktree_path: worktree_root,
                changed_directory: true,
                branch_name: Some(current_branch.to_string()),
                deletion_mode: BranchDeletionMode::SafeDelete,
                target_branch: Some(target_branch.to_string()),
                integration_reason,
                force_worktree: false,
                expected_path,
                removed_commit: feature_commit.clone(),
            };
            crate::output::handle_remove_output(&remove_result, false, verify, false, false)?;
            true
        };

        if verify {
            // Post-merge hooks run in the destination worktree (target), but bare vars
            // point to the Active (feature branch) per the template variable model.
            // The destination worktree is the execution context (cwd).
            let ctx =
                CommandContext::new(repo, config, Some(&current_branch), &destination_path, yes);
            let display_path = if removed {
                crate::output::post_hook_display_path(&destination_path)
            } else {
                crate::output::pre_hook_display_path(&destination_path)
            };

            // Override bare vars to Active (feature branch identity)
            let mut extra: Vec<(&str, &str)> = vec![("target", target_branch.as_str())];
            if let Some(ref p) = target_wt_path_str {
                extra.push(("target_worktree_path", p));
            }
            // Active = feature: override worktree_path and friends
            extra.push(("worktree_path", &feature_path_str));
            extra.push(("worktree", &feature_path_str)); // deprecated alias
            extra.push(("worktree_name", &feature_name));
            if let Some(ref c) = feature_commit {
                extra.push(("commit", c));
            }
            if let Some(ref sc) = feature_short_commit {
                extra.push(("short_commit", sc));
            }

            for steps in prepare_background_hooks(&ctx, HookType::PostMerge, &extra, display_path)?
            {
                spawn_hook_pipeline(&ctx, steps)?;
            }
        }

        if json_mode {
            let mut output = match &landing_report {
                Some(report) => merge_json(&current_branch, &target_branch, report),
                None => serde_json::json!({ "branch": current_branch, "target": target_branch }),
            };
            output["committed"] = serde_json::json!(committed);
            output["squashed"] = serde_json::json!(squashed);
            output["rebased"] = serde_json::json!(rebased);
            output["removed"] = serde_json::json!(removed);
            println!("{}", serde_json::to_string_pretty(&output)?);
        }

        Ok(())
    };
    match finish() {
        Err(e) if landing_report.is_some() => {
            let report = landing_report.as_ref();
            let e = rebase_landing::after_landing(e, report.map_or(0, |r| r.pr), &target_branch);
            if json_mode && let Some(report) = report {
                let mut doc = merge_json(&current_branch, &target_branch, report);
                doc["error"] = serde_json::json!(format!("{e:#}"));
                println!("{}", serde_json::to_string_pretty(&doc)?);
            }
            Err(e)
        }
        other => other,
    }
}

/// The JSON document of a rebase landing: the landing's report next to what the
/// merge did. Printed once, at the end of a run or when a step after the landing
/// fails.
fn merge_json(branch: &str, target: &str, report: &LandingReport) -> serde_json::Value {
    serde_json::json!({
        "branch": branch,
        "target": target,
        "landing": report.landing,
        "pr": report.pr,
        "base": report.base,
        "tip": report.tip,
        "landed": report.landed,
    })
}

/// The gated head with its base, and the landing request, for a rebase landing.
///
/// Called once the gates passed on a head that contains the current
/// `origin/<target>`. Refuses an ungated head, a run in which no gate ran, a
/// branch shape a rebase cannot land and an `--expect-commits` that disagrees.
fn rebase_landing_request(
    repo: &Repository,
    target_branch: &str,
    base: &str,
    expect_commits: Option<u32>,
    gated: Option<&GatedHead>,
    emit_json: bool,
) -> anyhow::Result<(GatedHead, rebase_landing::RebaseLanding)> {
    let gated = gated.ok_or_else(rebase_landing::refuse_ungated)?;
    if gated.gates == 0 {
        return Err(rebase_landing::refuse_no_gates());
    }
    // A gate may have written files; only the commit is landed, so the gated
    // head and the working copy must be the same thing.
    if repo.current_worktree().is_dirty()? {
        return Err(rebase_landing::refuse_dirty(
            "a pre-merge gate left uncommitted changes in the worktree, so what was gated is not \
what would land; make the gates leave the worktree clean",
        ));
    }
    if !repo.run_command_check(&["merge-base", "--is-ancestor", base, "HEAD"])? {
        return Err(rebase_landing::stale_branch(target_branch));
    }
    let commits = rebase_landing::check_shape(repo, base, target_branch)?;
    if let Some(expected) = expect_commits
        && expected != commits
    {
        return Err(rebase_landing::refuse_count(expected, commits));
    }
    Ok((
        gated.clone().with_base(base.to_string()),
        rebase_landing::RebaseLanding { commits, emit_json },
    ))
}

/// How many times the pre-merge gates may run while the target keeps moving.
const MAX_BASE_ATTEMPTS: u32 = 3;

/// Run the pre-merge gates in the feature worktree that `keep` accepts; returns
/// how many commands ran.
fn run_pre_merge_gates(
    ctx: &CommandContext,
    target_branch: &str,
    target_worktree_path: Option<&str>,
    keep: &dyn Fn(HookSource, Option<&str>) -> bool,
) -> anyhow::Result<usize> {
    let mut extra: Vec<(&str, &str)> = vec![("target", target_branch)];
    if let Some(p) = target_worktree_path {
        extra.push(("target_worktree_path", p));
    }
    execute_hook_selected(
        ctx,
        HookType::PreMerge,
        &extra,
        FailureStrategy::FailFast,
        crate::output::pre_hook_display_path(ctx.worktree_path),
        keep,
    )
}

/// The `origin/<target>` commit HEAD contains, or `None` when it cannot be
/// established. `None` makes the next pass re-run every gate.
fn gated_base(repo: &Repository, target_branch: &str) -> Option<String> {
    let remote_target = format!("refs/remotes/origin/{target_branch}");
    let base = repo
        .run_command(&["rev-parse", "--verify", "-q", &remote_target])
        .ok()?
        .trim()
        .to_string();
    let contained = repo
        .run_command_check(&["merge-base", "--is-ancestor", &base, "HEAD"])
        .ok()?;
    contained.then_some(base)
}

/// Fetch `origin/<target>` and report whether HEAD already contains it.
///
/// Always fetches, even with `--no-fetch`: publishing needs the network anyway
/// and a stale cached ref is exactly what this check exists to catch. The fetch
/// names the tracking ref, so a `remote.origin.fetch` that omits the target
/// cannot leave `origin/<target>` stale.
fn origin_target_is_current(repo: &Repository, target_branch: &str) -> anyhow::Result<bool> {
    fetch_origin_branch(repo, target_branch).with_context(|| {
        format!("failed to fetch origin/{target_branch} to check the base before publishing")
    })?;
    repo.run_command_check(&[
        "merge-base",
        "--is-ancestor",
        &format!("origin/{target_branch}"),
        "HEAD",
    ])
}

/// Bring `origin/<target>` into the branch; returns whether history was rewritten.
/// Stops first if origin's copy of the branch holds a commit HEAD lacks.
///
/// A branch already on origin is updated by merging the target in: a rebase
/// would rewrite commits origin holds, diverge from `origin/<branch>` and be
/// refused as a push. A branch never pushed is rebased. `--no-rebase` refuses
/// either way, since it asks for a branch that already contains the target.
fn bring_in_origin_target(
    repo: &Repository,
    branch: &str,
    target_branch: &str,
    rebase_allowed: bool,
) -> anyhow::Result<bool> {
    // Merging the target into a branch origin leads would fold in commits no gate
    // saw; stop (and name them) before touching the branch.
    ensure_no_foreign_commits(repo, branch)?;
    if !origin_has_branch(repo, branch)? {
        rebase_onto_origin_target(target_branch, rebase_allowed)?;
        return Ok(true);
    }
    if !rebase_allowed {
        return Err(worktrunk::git::GitError::NotRebased {
            target_branch: format!("origin/{target_branch}"),
        }
        .into());
    }
    merge_origin_target(repo, branch, target_branch)?;
    Ok(false)
}

/// Merge `origin/<target>` into the current branch with a merge commit.
///
/// On a conflict the merge is aborted so the worktree is left as it was, and the
/// error names the conflicting files and how to resolve them by hand.
fn merge_origin_target(repo: &Repository, branch: &str, target_branch: &str) -> anyhow::Result<()> {
    let remote_target = format!("origin/{target_branch}");
    let wt = repo.current_worktree();
    let Err(error) = wt.run_command(&["merge", "--no-edit", &remote_target]) else {
        return Ok(());
    };
    let conflicts = wt
        .run_command(&["diff", "--name-only", "--diff-filter=U"])
        .unwrap_or_default();
    let in_progress = wt
        .run_command(&["rev-parse", "-q", "--verify", "MERGE_HEAD"])
        .is_ok();
    if in_progress {
        wt.run_command(&["merge", "--abort"])
            .context("failed to abort the conflicted merge; run `git merge --abort` yourself")?;
    }
    let files = conflicts.lines().collect::<Vec<_>>().join(", ");
    let detail = if files.is_empty() {
        format!("{error:#}")
    } else {
        format!("conflicts in {files}")
    };
    Err(anyhow::anyhow!(
        "origin/{branch} already exists, so wt brings {remote_target} into {branch} with a merge \
commit rather than rewriting it, and that merge failed ({detail}). The merge was aborted and \
nothing was pushed or merged. Resolve it yourself: run `git merge {remote_target}` in this \
worktree, fix the conflicts, commit, then re-run `wt merge`."
    ))
}

/// Rebase the branch onto `origin/<target>`; `--no-rebase` refuses instead.
fn rebase_onto_origin_target(target_branch: &str, rebase_allowed: bool) -> anyhow::Result<()> {
    let remote_target = format!("origin/{target_branch}");
    if !rebase_allowed {
        return Err(worktrunk::git::GitError::NotRebased {
            target_branch: remote_target,
        }
        .into());
    }
    super::step_commands::handle_rebase(Some(&remote_target))?;
    Ok(())
}

/// BRW-GMDDRC: the message for the provider's squash-merge on the publish path,
/// WITHOUT rewriting local history (the provider does the actual squash).
///
/// The range is the branch's own commits against `origin/<target>`; merge commits
/// (a target brought in by `merge_origin_target`) are not counted or listed.
/// - No non-merge commit: `None` (the provider falls back to the PR title).
/// - One: that commit's own subject (`%s`) and body (`%b`), passed explicitly so
///   neither the PR text nor the squash commit depends on HEAD, which may be a
///   merge commit.
/// - Several: an LLM-generated message.
fn provider_squash_message(
    repo: &Repository,
    current_branch: &str,
    target_branch: &str,
    commit_generation: &worktrunk::config::CommitGenerationConfig,
) -> anyhow::Result<Option<String>> {
    let remote_target = format!("origin/{target_branch}");
    let Some(merge_base) = repo.merge_base("HEAD", &remote_target)? else {
        return Ok(None);
    };
    let range = format!("{merge_base}..HEAD");
    let shas = repo.run_command(&["rev-list", "--no-merges", &range])?;
    let mut shas = shas.lines();
    let (Some(only), None) = (shas.next(), shas.next()) else {
        let subjects = repo.run_command(&["log", "--no-merges", "--format=%s", &range])?;
        let subjects: Vec<String> = subjects.lines().map(String::from).collect();
        if subjects.is_empty() {
            return Ok(None);
        }
        let repo_root = repo.current_worktree().root()?;
        let repo_name = repo_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("repo");
        let message = crate::llm::generate_squash_message(
            target_branch,
            &merge_base,
            &subjects,
            current_branch,
            repo_name,
            commit_generation,
        )?;
        return Ok(Some(message));
    };
    // Subject from %s (git folds a wrapped subject paragraph onto one line) and
    // body from %b, so the first line is exactly the subject whatever the raw
    // message's line breaks.
    let subject = repo.run_command(&["log", "-1", "--no-show-signature", "--format=%s", only])?;
    let body = repo.run_command(&["log", "-1", "--no-show-signature", "--format=%b", only])?;
    let (subject, body) = (subject.trim(), body.trim());
    if body.is_empty() {
        return Ok(Some(subject.to_string()));
    }
    Ok(Some(format!("{subject}\n\n{body}")))
}

/// Extract the squashed PR number from a successful `ReconcileOutcome`
/// (BRW-2GX4LP). Returns `None` for the draft-PR variant since no merge happened.
fn squash_pr_number(outcome: &super::worktree::ReconcileOutcome) -> Option<u32> {
    use super::worktree::ReconcileOutcome::*;
    match outcome {
        FirstPush { pr_number } | AlreadyPushed { pr_number } | FastForwardPushed { pr_number } => {
            Some(*pr_number)
        }
        OpenedDraftPr { .. } => None,
    }
}

/// Emit a post-merge summary line showing the new target HEAD sha and the PR
/// URL that produced the squash commit (BRW-2GX4LP). Both lookups fail-safe:
/// if the sha can't be resolved we omit it, and if the PR URL can't be fetched
/// we fall back to just the PR number. Network failure shouldn't fail the
/// merge — the merge has already landed.
fn emit_post_merge_summary(repo: &Repository, target_branch: &str, pr_number: u32) {
    let sha = repo
        .run_command(&[
            "rev-parse",
            "--short",
            &format!("refs/heads/{target_branch}"),
        ])
        .ok()
        .map(|s| s.trim().to_string());

    let pr_url = pr_view_url(repo, pr_number);

    let pr_part = match pr_url.as_deref() {
        Some(url) => format!("PR #{pr_number} — {url}"),
        None => format!("PR #{pr_number}"),
    };
    let line = match sha {
        Some(sha) => format!("{target_branch} advanced to {sha} ({pr_part})"),
        None => format!("{target_branch} advanced ({pr_part})"),
    };
    eprintln!("{}", info_message(line));
}

/// Look up the PR's HTML URL via `gh pr view <num> --json url --jq .url`.
/// Returns `None` if `gh` isn't available, the PR isn't reachable, or the
/// output is empty. Used only for display; never fails the merge.
fn pr_view_url(repo: &Repository, pr_number: u32) -> Option<String> {
    use worktrunk::shell_exec::Cmd;
    let cwd = repo.current_worktree().root().ok()?;
    let output = Cmd::new("gh")
        .args([
            "pr",
            "view",
            &pr_number.to_string(),
            "--json",
            "url",
            "--jq",
            ".url",
        ])
        .current_dir(cwd)
        .external("merge-summary:gh")
        .run()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if url.is_empty() { None } else { Some(url) }
}
