//! Configuration section structs.
//!
//! These structs represent individual configuration sections that can be set
//! globally or per-project. Each implements the `Merge` trait for layering.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::merge::{Merge, merge_optional};
use crate::config::HooksConfig;
use crate::config::commands::CommandConfig;
use crate::config::is_default;

/// Env var set by wt on every subprocess it spawns (see `shell_exec.rs`).
/// Presence indicates the wt invocation is nested inside another wt
/// lifecycle (e.g. a hook calling wt), which in the Grokr-Labs fork is
/// treated as an "agent session" for context-dependent defaults.
const HOOK_CONTEXT_ENV_VAR: &str = "WT_HOOK_CONTEXT";

/// Env var set by Claude Code when executing tools. Presence indicates
/// wt is running as part of an agent-driven workflow, where the swarm
/// defaults (`push_to_origin = true`) are appropriate.
const CLAUDE_AGENT_ENV_VAR: &str = "CLAUDE_AGENT_ID";

/// Returns true when wt is running inside an agent-driven context, used
/// to pick context-aware defaults for config fields (e.g. `push_to_origin`).
/// Agent sessions default to the remote-reconciliation path; humans default
/// to the pre-`v0.38` opt-in model.
fn is_agent_session_default() -> bool {
    is_agent_session(|var| std::env::var_os(var).is_some())
}

/// Pure core of [`is_agent_session_default`] — takes an env presence
/// predicate so unit tests can inject arbitrary env without racing with
/// the process-global env.
fn is_agent_session<F>(env_present: F) -> bool
where
    F: Fn(&str) -> bool,
{
    env_present(HOOK_CONTEXT_ENV_VAR) || env_present(CLAUDE_AGENT_ENV_VAR)
}

/// What to stage before committing
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize, JsonSchema,
)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "kebab-case")]
pub enum StageMode {
    /// Stage everything: untracked files + unstaged tracked changes
    #[default]
    All,
    /// Stage tracked changes only (like `git add -u`)
    Tracked,
    /// Stage nothing, commit only what's already in the index
    None,
}

/// Configuration for commit message generation
///
/// The command is a shell string executed via `sh -c`. Environment variables
/// can be set inline (e.g., `MAX_THINKING_TOKENS=0 claude -p ...`).
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq, JsonSchema)]
pub struct CommitGenerationConfig {
    /// Shell command to invoke for generating commit messages
    ///
    /// Examples:
    /// - `"llm -m claude-haiku-4.5"`
    /// - `"MAX_THINKING_TOKENS=0 claude -p --no-session-persistence --model=haiku"`
    ///
    /// The command receives the prompt via stdin and should output the commit message.
    #[serde(default)]
    pub command: Option<String>,

    /// Inline template for commit message prompt
    /// Available variables: {{ git_diff }}, {{ branch }}, {{ recent_commits }}, {{ repo }}
    #[serde(default)]
    pub template: Option<String>,

    /// Path to template file (mutually exclusive with template)
    /// Supports tilde expansion (e.g., "~/.config/worktrunk/commit-template.txt")
    #[serde(default, rename = "template-file")]
    pub template_file: Option<String>,

    /// Inline template for squash commit message prompt
    /// Available variables: {{ commits }}, {{ target_branch }}, {{ branch }}, {{ repo }}
    #[serde(default, rename = "squash-template")]
    pub squash_template: Option<String>,

    /// Path to squash template file (mutually exclusive with squash-template)
    /// Supports tilde expansion (e.g., "~/.config/worktrunk/squash-template.txt")
    #[serde(default, rename = "squash-template-file")]
    pub squash_template_file: Option<String>,
}

impl CommitGenerationConfig {
    /// Returns true if an LLM command is configured
    pub fn is_configured(&self) -> bool {
        self.command
            .as_ref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    }
}

impl Merge for CommitGenerationConfig {
    fn merge_with(&self, other: &Self) -> Self {
        // For template/template_file pairs: if project sets one, it clears the other
        // This prevents violating mutual exclusivity when global has one and project has the other
        let (template, template_file) = if other.template.is_some() {
            (other.template.clone(), None)
        } else if other.template_file.is_some() {
            (None, other.template_file.clone())
        } else {
            (self.template.clone(), self.template_file.clone())
        };

        let (squash_template, squash_template_file) = if other.squash_template.is_some() {
            (other.squash_template.clone(), None)
        } else if other.squash_template_file.is_some() {
            (None, other.squash_template_file.clone())
        } else {
            (
                self.squash_template.clone(),
                self.squash_template_file.clone(),
            )
        };

        Self {
            command: other.command.clone().or_else(|| self.command.clone()),
            template,
            template_file,
            squash_template,
            squash_template_file,
        }
    }
}

/// Configuration for the `wt list` command
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, JsonSchema)]
pub struct ListConfig {
    /// Show CI and `main` diffstat by default
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full: Option<bool>,

    /// Include branches without worktrees by default
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branches: Option<bool>,

    /// Include remote branches by default
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remotes: Option<bool>,

    /// Enable LLM-generated branch summaries (picker tab 5 + list Summary column).
    /// Requires `[commit.generation] command` to be configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<bool>,

    /// Per-task timeout in milliseconds.
    /// Kills individual git commands that exceed this duration. Applies to both
    /// `wt list` and the `wt switch` picker. Set to 0 to explicitly disable
    /// (useful to override a global setting). Disabled when --full is used.
    #[serde(rename = "task-timeout-ms", skip_serializing_if = "Option::is_none")]
    pub task_timeout_ms: Option<u64>,

    /// Wall-clock budget for the entire collect phase in milliseconds.
    /// Tasks that complete within the budget contribute data; tasks still
    /// running when it expires are abandoned silently. Set to 0 to disable.
    /// Disabled when --full is used. Default: no budget (wait for all results).
    #[serde(rename = "timeout-ms", skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl ListConfig {
    /// Show CI and `main` diffstat by default (default: false)
    pub fn full(&self) -> bool {
        self.full.unwrap_or(false)
    }

    /// Include branches without worktrees by default (default: false)
    pub fn branches(&self) -> bool {
        self.branches.unwrap_or(false)
    }

    /// Include remote branches by default (default: false)
    pub fn remotes(&self) -> bool {
        self.remotes.unwrap_or(false)
    }

    /// Enable LLM-generated branch summaries (default: false)
    pub fn summary(&self) -> bool {
        self.summary.unwrap_or(false)
    }

    /// Per-task command timeout (default: None — no per-command timeout).
    /// Returns `None` when disabled (task_timeout_ms = 0 or unset).
    pub fn task_timeout(&self) -> Option<std::time::Duration> {
        self.task_timeout_ms
            .filter(|&ms| ms > 0)
            .map(std::time::Duration::from_millis)
    }

    /// Wall-clock budget for the collect phase (default: None — no budget).
    /// Returns `None` when disabled (timeout_ms = 0 or unset).
    pub fn timeout(&self) -> Option<std::time::Duration> {
        self.timeout_ms
            .filter(|&ms| ms > 0)
            .map(std::time::Duration::from_millis)
    }
}

impl Merge for ListConfig {
    fn merge_with(&self, other: &Self) -> Self {
        Self {
            full: other.full.or(self.full),
            branches: other.branches.or(self.branches),
            remotes: other.remotes.or(self.remotes),
            summary: other.summary.or(self.summary),
            task_timeout_ms: other.task_timeout_ms.or(self.task_timeout_ms),
            timeout_ms: other.timeout_ms.or(self.timeout_ms),
        }
    }
}

/// Configuration for the `wt step commit` command
///
/// Also used by `wt merge` for shared settings like `stage`.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, JsonSchema)]
pub struct CommitConfig {
    /// What to stage before committing (default: all)
    /// Values: "all", "tracked", "none"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<StageMode>,

    /// LLM commit message generation settings
    ///
    /// Nested under `[commit.generation]` in TOML.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<CommitGenerationConfig>,
}

impl CommitConfig {
    /// What to stage before committing (default: All)
    pub fn stage(&self) -> StageMode {
        self.stage.unwrap_or_default()
    }
}

impl Merge for CommitConfig {
    fn merge_with(&self, other: &Self) -> Self {
        Self {
            stage: other.stage.or(self.stage),
            generation: match (&self.generation, &other.generation) {
                (None, None) => None,
                (Some(s), None) => Some(s.clone()),
                (None, Some(o)) => Some(o.clone()),
                (Some(s), Some(o)) => Some(s.merge_with(o)),
            },
        }
    }
}

/// How to reconcile a local-squashed feature branch against a remote branch
/// that already carries the pre-squash commits.
///
/// In agent-only workflows, feature branches are pushed to origin with
/// intermediate commits because CI, PR review, and multi-session handoffs all
/// require the commits to be resolvable on the remote. When `wt merge` later
/// produces a local squash of the same branch, a plain `git push` fails
/// non-fast-forward. Force-push is disallowed by convention in governed repos.
///
/// This enum names the three strategies available to recover without
/// force-pushing.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize, JsonSchema,
)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "kebab-case")]
pub enum RemoteDivergenceStrategy {
    /// Delegate the squash to the remote via `gh pr merge --squash`. Safest and
    /// fastest: no force-push, no secondary branches, `main` ends up with one
    /// clean squash commit. Requires an open PR (wt opens a draft one if
    /// absent and `auto_open_pr_if_missing` is true).
    ///
    /// GitHub squashes the PR's REMOTE head, so wt proceeds only when that head's
    /// tree equals local HEAD's tree (a local squash or rebase of the same
    /// content). Otherwise it refuses, naming the unpushed local commits and the
    /// `restack` recovery. It also refuses when that head is based on an older
    /// target than local HEAD, because GitHub's squash would then differ from
    /// the gated content. The merge is bound to the verified head sha, and the
    /// squash commit is checked against the gated content afterwards.
    #[default]
    RemoteSquash,

    /// Create `<branch>-vN` from the local squash, push it as a fresh remote
    /// branch, close the current PR as superseded, and open a new PR with the
    /// `-vN` branch as head. Canonical pwm-os recovery pattern.
    Restack,

    /// Fail the merge with a clear error naming the recovery commands. No
    /// side effects. Intended for careful human-supervised runs.
    Abort,
}

/// Configuration for the `wt merge` command
///
/// Note: `stage` defaults from `[commit]` section, not here.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, JsonSchema)]
pub struct MergeConfig {
    /// Squash commits when merging (default: true)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub squash: Option<bool>,

    /// Commit, squash, and rebase during merge (default: true)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<bool>,

    /// Rebase onto target branch before merging (default: true)
    ///
    /// When false, merge fails if branch is not already rebased.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebase: Option<bool>,

    /// Remove worktree after merge (default: true)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remove: Option<bool>,

    /// Run project hooks (default: true)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<bool>,

    /// Fast-forward merge instead of creating a merge commit (default: true)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ff: Option<bool>,

    /// Have wt push the feature branch to origin during merge, with divergence-
    /// aware reconciliation (default: false).
    ///
    /// When false, origin push remains a project-level `[[pre-merge]]` hook
    /// responsibility — the pre-`v0.38` behavior. When true, wt performs the
    /// push itself using the strategy in `on_diverged_remote` if the remote
    /// has diverged from the local squash. Projects enabling this should
    /// remove their project-level push hook to avoid a double-push.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_to_origin: Option<bool>,

    /// Strategy to apply when `push_to_origin = true` and the local squash
    /// diverges from the remote (default: `remote-squash`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_diverged_remote: Option<RemoteDivergenceStrategy>,

    /// When `push_to_origin = true` and remote-squash requires an open PR
    /// that doesn't exist, auto-open a PR targeting the merge target
    /// (default: true). Setting false causes the merge to abort with a clear
    /// error telling the operator to open the PR first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_open_pr_if_missing: Option<bool>,

    /// Open auto-created PRs as drafts (default: false). When false, wt opens
    /// the PR ready-for-review and the immediate squash-merge step succeeds in
    /// one shot. When true, wt opens the PR as a draft and stops cleanly —
    /// GitHub's merge API rejects drafts (HTTP 405), so the operator marks it
    /// ready and re-runs `wt merge` (which finds the existing PR and merges).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<bool>,
}

impl MergeConfig {
    /// Squash commits when merging (default: true)
    pub fn squash(&self) -> bool {
        self.squash.unwrap_or(true)
    }

    /// Commit, squash, and rebase during merge (default: true)
    pub fn commit(&self) -> bool {
        self.commit.unwrap_or(true)
    }

    /// Rebase onto target branch before merging (default: true)
    pub fn rebase(&self) -> bool {
        self.rebase.unwrap_or(true)
    }

    /// Remove worktree after merge (default: true)
    pub fn remove(&self) -> bool {
        self.remove.unwrap_or(true)
    }

    /// Run project hooks (default: true)
    pub fn verify(&self) -> bool {
        self.verify.unwrap_or(true)
    }

    /// Fast-forward merge instead of creating a merge commit (default: true)
    pub fn ff(&self) -> bool {
        self.ff.unwrap_or(true)
    }

    /// Whether wt pushes the feature branch to origin itself.
    ///
    /// Default is `false` for humans — origin push stays a project-level
    /// `[[pre-merge]]` hook responsibility, preserving the pre-`v0.38` model.
    /// In agent sessions (detected via `WT_HOOK_CONTEXT` or `CLAUDE_AGENT_ID`)
    /// the default flips to `true` so agents get divergence-aware remote
    /// reconciliation without per-project config opt-in — this eliminates the
    /// manual `wt-restack` dance that swarm workflows previously required when
    /// a feature branch was pushed to origin before the local squash.
    ///
    /// An explicit `push_to_origin = true|false` in config always wins over
    /// the context-default.
    pub fn push_to_origin(&self) -> bool {
        self.push_to_origin.unwrap_or_else(is_agent_session_default)
    }

    /// Strategy for reconciling a diverged remote (default: `RemoteSquash`).
    pub fn on_diverged_remote(&self) -> RemoteDivergenceStrategy {
        self.on_diverged_remote.unwrap_or_default()
    }

    /// Whether to auto-open a PR when remote-squash needs one (default: true).
    pub fn auto_open_pr_if_missing(&self) -> bool {
        self.auto_open_pr_if_missing.unwrap_or(true)
    }

    /// Whether auto-opened PRs should be drafts (default: false).
    ///
    /// `false` is the only setting that completes the merge cycle in one
    /// invocation: GitHub's merge API refuses drafts with HTTP 405, so the
    /// auto-merge step would otherwise fail and require operator intervention.
    pub fn draft(&self) -> bool {
        self.draft.unwrap_or(false)
    }
}

impl Merge for MergeConfig {
    fn merge_with(&self, other: &Self) -> Self {
        Self {
            squash: other.squash.or(self.squash),
            commit: other.commit.or(self.commit),
            rebase: other.rebase.or(self.rebase),
            remove: other.remove.or(self.remove),
            verify: other.verify.or(self.verify),
            ff: other.ff.or(self.ff),
            push_to_origin: other.push_to_origin.or(self.push_to_origin),
            on_diverged_remote: other.on_diverged_remote.or(self.on_diverged_remote),
            auto_open_pr_if_missing: other
                .auto_open_pr_if_missing
                .or(self.auto_open_pr_if_missing),
            draft: other.draft.or(self.draft),
        }
    }
}

/// Configuration for the `wt switch` interactive picker.
///
/// New format under `[switch.picker]`. Replaces the deprecated `[select]` section.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, JsonSchema)]
pub struct SwitchPickerConfig {
    /// Pager command with flags for diff preview
    ///
    /// Overrides git's core.pager for the interactive picker's preview panel.
    /// Use this to specify pager flags needed for non-TTY contexts.
    ///
    /// Example: `pager = "delta --paging=never"`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pager: Option<String>,
}

impl SwitchPickerConfig {
    /// Pager command for diff preview (default: None, uses git default)
    pub fn pager(&self) -> Option<&str> {
        self.pager.as_deref()
    }
}

impl Merge for SwitchPickerConfig {
    fn merge_with(&self, other: &Self) -> Self {
        Self {
            pager: other.pager.clone().or_else(|| self.pager.clone()),
        }
    }
}

/// Configuration for the `wt switch` command
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, JsonSchema)]
pub struct SwitchConfig {
    /// Change directory after switch (default: true)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cd: Option<bool>,

    /// Picker settings for the interactive selector
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picker: Option<SwitchPickerConfig>,
}

impl SwitchConfig {
    /// Change directory after switch (default: true)
    pub fn cd(&self) -> bool {
        self.cd.unwrap_or(true)
    }
}

impl Merge for SwitchConfig {
    fn merge_with(&self, other: &Self) -> Self {
        Self {
            cd: other.cd.or(self.cd),
            picker: match (&self.picker, &other.picker) {
                (None, None) => None,
                (Some(s), None) => Some(s.clone()),
                (None, Some(o)) => Some(o.clone()),
                (Some(s), Some(o)) => Some(s.merge_with(o)),
            },
        }
    }
}

/// Configuration for `wt step copy-ignored`
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, JsonSchema)]
pub struct CopyIgnoredConfig {
    /// Gitignore-style patterns to exclude from `wt step copy-ignored`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

impl CopyIgnoredConfig {
    pub fn merged_with(&self, other: &Self) -> Self {
        let mut exclude = self.exclude.clone();
        for pattern in &other.exclude {
            if !exclude.contains(pattern) {
                exclude.push(pattern.clone());
            }
        }
        Self { exclude }
    }
}

impl Merge for CopyIgnoredConfig {
    fn merge_with(&self, other: &Self) -> Self {
        self.merged_with(other)
    }
}

/// Configuration for `wt step` subcommands.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, JsonSchema)]
pub struct StepConfig {
    /// Configuration for `wt step copy-ignored`.
    #[serde(
        default,
        rename = "copy-ignored",
        skip_serializing_if = "Option::is_none"
    )]
    pub copy_ignored: Option<CopyIgnoredConfig>,
}

impl StepConfig {
    /// Returns the resolved copy-ignored config, defaulting to empty if unset.
    pub fn copy_ignored(&self) -> CopyIgnoredConfig {
        self.copy_ignored.clone().unwrap_or_default()
    }
}

impl Merge for StepConfig {
    fn merge_with(&self, other: &Self) -> Self {
        Self {
            copy_ignored: merge_optional(self.copy_ignored.as_ref(), other.copy_ignored.as_ref()),
        }
    }
}

/// Per-project overrides in the user's config file
///
/// Stored under `[projects."project-id"]` in the user's config.
/// These are user preferences (not checked into git) that override
/// the corresponding global settings when set.
///
/// # TOML Format
/// ```toml
/// [projects."github.com/user/repo"]
/// worktree-path = ".worktrees/{{ branch | sanitize }}"
///
/// [projects."github.com/user/repo".commit.generation]
/// command = "llm -m gpt-4"
///
/// [projects."github.com/user/repo".list]
/// full = true
///
/// [projects."github.com/user/repo".merge]
/// squash = false
/// ```
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default, JsonSchema)]
pub struct UserProjectOverrides {
    /// Commands that have been approved for automatic execution in this project
    #[serde(
        default,
        rename = "approved-commands",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub approved_commands: Vec<String>,

    /// Per-project hooks (append to global hooks)
    #[serde(flatten, default)]
    pub hooks: HooksConfig,

    /// Per-project worktree path template override
    #[serde(
        rename = "worktree-path",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_path: Option<String>,

    #[serde(default, skip_serializing_if = "is_default")]
    pub list: ListConfig,

    #[serde(default, skip_serializing_if = "is_default")]
    pub commit: CommitConfig,

    #[serde(default, skip_serializing_if = "is_default")]
    pub merge: MergeConfig,

    #[serde(default, skip_serializing_if = "is_default")]
    pub switch: SwitchConfig,

    #[serde(default, skip_serializing_if = "is_default")]
    pub step: StepConfig,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aliases: BTreeMap<String, CommandConfig>,
}

#[cfg(test)]
mod agent_session_default_tests {
    use super::*;

    #[test]
    fn agent_session_false_when_no_env_set() {
        assert!(!is_agent_session(|_| false));
    }

    #[test]
    fn agent_session_true_when_wt_hook_context_set() {
        assert!(is_agent_session(|v| v == HOOK_CONTEXT_ENV_VAR));
    }

    #[test]
    fn agent_session_true_when_claude_agent_id_set() {
        assert!(is_agent_session(|v| v == CLAUDE_AGENT_ENV_VAR));
    }

    #[test]
    fn push_to_origin_defaults_false_for_humans() {
        let config = MergeConfig::default();
        let would_push = config.push_to_origin.unwrap_or(false);
        assert!(!would_push);
    }

    #[test]
    fn push_to_origin_defaults_true_for_agents() {
        let config = MergeConfig::default();
        let would_push = config.push_to_origin.unwrap_or(true);
        assert!(would_push);
    }

    #[test]
    fn explicit_false_wins_over_agent_default() {
        let config = MergeConfig {
            push_to_origin: Some(false),
            ..Default::default()
        };
        let resolved = config.push_to_origin.unwrap_or(true);
        assert!(
            !resolved,
            "explicit push_to_origin=false must win over agent default"
        );
    }

    #[test]
    fn explicit_true_same_in_agent_and_human() {
        let config = MergeConfig {
            push_to_origin: Some(true),
            ..Default::default()
        };
        assert!(config.push_to_origin.unwrap_or(false));
        assert!(config.push_to_origin.unwrap_or(true));
    }
}
