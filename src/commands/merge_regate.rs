//! Selective re-gating for `wt merge`.
//!
//! When `origin/<target>` advances while the pre-merge gates run, `wt merge`
//! brings it in and gates again. A gate that declares the paths it depends on
//! (`[pre-merge-paths]` in the project config) is skipped on such a re-run when
//! none of the newly brought-in paths match.
//!
//! Declarations are read from the committed `.config/wt.toml` of the
//! `origin/<target>` commit the gates are checked against, never from the branch:
//! a branch that edits its own `[pre-merge-paths]` cannot narrow what its own
//! merge re-runs. A target without the section skips nothing. Gate names and
//! commands still come from the branch (they decide what runs); signing those
//! changes is the project's job, not wt's.
//!
//! The invariant is that wt never merges a combination whose relevant gates did
//! not run, so the rule is identity by declaration, never by exclusion: a gate is
//! skipped only when it is a named project gate, its name is declared exactly
//! once, and the set of changed paths is known and matches none of its globs.
//! Every other case (user gate, unnamed gate, undeclared gate, duplicate name,
//! changed project config, unknown change set) re-runs.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use anyhow::{Context, bail};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Deserialize;
use worktrunk::git::Repository;

use super::hooks::HookSource;

/// Project config path, relative to the repository root.
pub(crate) const PROJECT_CONFIG_PATH: &str = ".config/wt.toml";

/// The globs each project gate declared, validated.
#[derive(Debug, Default)]
pub(crate) struct GatePaths {
    declared: BTreeMap<String, GlobSet>,
    /// Declared names that two or more project gates share.
    duplicate: BTreeSet<String>,
}

impl GatePaths {
    /// Validate the `[pre-merge-paths]` table against the project gates.
    ///
    /// `project_gates` holds the name of every project pre-merge command (`None`
    /// for an unnamed one). Returns the table plus warnings for declarations that
    /// name no gate. A malformed declaration is an error: silently ignoring it
    /// would re-run forever or, worse, skip on a pattern that never matches.
    pub(crate) fn load(
        declarations: &BTreeMap<String, Vec<String>>,
        project_gates: &[Option<String>],
    ) -> anyhow::Result<(Self, Vec<String>)> {
        let mut declared = BTreeMap::new();
        let mut duplicate = BTreeSet::new();
        let mut warnings = Vec::new();
        for (name, patterns) in declarations {
            declared.insert(name.clone(), build_globs(name, patterns)?);
            let uses = project_gates
                .iter()
                .filter(|gate| gate.as_deref() == Some(name.as_str()))
                .count();
            match uses {
                0 => warnings.push(format!(
                    "[pre-merge-paths] declares `{name}`, but no project pre-merge gate has that \
name; it is ignored (a renamed gate re-runs every time)"
                )),
                1 => {}
                _ => {
                    duplicate.insert(name.clone());
                }
            }
        }
        Ok((
            Self {
                declared,
                duplicate,
            },
            warnings,
        ))
    }

    /// The first path in `changed` that gate `name` depends on, if any.
    ///
    /// A path matches when it, or any directory above it, matches a glob, so
    /// `worker` covers everything under `worker/`.
    fn first_match(&self, name: &str, changed: &BTreeSet<String>) -> Option<String> {
        let globs = self.declared.get(name)?;
        changed
            .iter()
            .find(|path| matches_path(globs, path))
            .cloned()
    }

    /// Whether gate `name` depends on `path`.
    #[cfg(test)]
    fn matches(&self, name: &str, path: &str) -> bool {
        self.declared
            .get(name)
            .is_some_and(|globs| matches_path(globs, path))
    }
}

fn build_globs(name: &str, patterns: &[String]) -> anyhow::Result<GlobSet> {
    if patterns.is_empty() {
        bail!(
            "[pre-merge-paths] `{name}` is an empty list. List the paths the gate depends on, \
or remove the entry so the gate always re-runs"
        );
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let normalized = validate_pattern(name, pattern)?;
        // Case-insensitive always: a case-insensitive checkout (macOS) can bring
        // in `Worker/x` for a gate declared on `worker/**`; over-matching only
        // adds re-runs.
        let glob = GlobBuilder::new(normalized)
            .literal_separator(true)
            .case_insensitive(true)
            .build()
            .with_context(|| {
                format!("[pre-merge-paths] `{name}` has an invalid glob `{pattern}`")
            })?;
        builder.add(glob);
    }
    builder
        .build()
        .with_context(|| format!("[pre-merge-paths] `{name}` could not be compiled"))
}

/// Reject patterns that cannot mean "a path relative to the repository root",
/// and strip a trailing `/`. Returns the pattern to compile.
fn validate_pattern<'a>(name: &str, pattern: &'a str) -> anyhow::Result<&'a str> {
    let trimmed = pattern.trim_end_matches('/');
    let reason = if trimmed.is_empty() {
        Some("it is empty")
    } else if trimmed.starts_with('/') || trimmed.chars().nth(1) == Some(':') {
        Some("it must be relative to the repository root")
    } else if trimmed.starts_with("./") {
        Some("it must not start with `./`")
    } else if trimmed.split('/').any(|part| part == "..") {
        Some("it must not contain `..`")
    } else if trimmed.starts_with('!') || trimmed.starts_with(':') {
        Some("negation and pathspec magic are not supported")
    } else {
        None
    };
    match reason {
        Some(reason) => bail!("[pre-merge-paths] `{name}` has the glob `{pattern}`, but {reason}"),
        None => Ok(trimmed),
    }
}

fn matches_path(globs: &GlobSet, path: &str) -> bool {
    let mut candidate = path;
    loop {
        if globs.is_match(candidate) {
            return true;
        }
        match candidate.rsplit_once('/') {
            Some((parent, _)) => candidate = parent,
            None => return false,
        }
    }
}

/// Paths that changed between two commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChangedPaths {
    Known(BTreeSet<String>),
    /// The change set could not be read reliably; the reason is for the user.
    Unknown(String),
}

impl ChangedPaths {
    /// Everything in either set; unknown if either is.
    fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::Known(mut a), Self::Known(b)) => {
                a.extend(b);
                Self::Known(a)
            }
            (Self::Unknown(reason), _) | (_, Self::Unknown(reason)) => Self::Unknown(reason),
        }
    }
}

/// Paths changed between `from` and `to`, with both sides of a rename listed.
///
/// `diff-tree -r -z --no-renames` is used instead of porcelain `git diff`: it
/// ignores `diff.renames`, `diff.relative` and `core.quotePath`, so the paths
/// are repository-root-relative, unquoted and a rename is a delete plus an add.
pub(crate) fn changed_paths(repo: &Repository, from: &str, to: &str) -> ChangedPaths {
    match repo.run_command(&[
        "diff-tree",
        "-r",
        "-z",
        "--name-only",
        "--no-renames",
        from,
        to,
    ]) {
        Ok(raw) => parse_changed(&raw),
        Err(error) => ChangedPaths::Unknown(format!("git diff-tree {from} {to} failed: {error:#}")),
    }
}

/// Paths changed since a gate last ran: what origin gained since its base, plus
/// what HEAD gained since the commit it ran on. The second set only ever adds
/// re-runs; it covers a rebase or merge result that differs from origin's delta.
pub(crate) fn changed_since_last_run(
    repo: &Repository,
    last_base: &str,
    last_commit: &str,
    base: &str,
    head: &str,
) -> ChangedPaths {
    changed_paths(repo, last_base, base).union(changed_paths(repo, last_commit, head))
}

fn parse_changed(raw: &str) -> ChangedPaths {
    let paths: BTreeSet<String> = raw
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect();
    // A lossy decode means a non-UTF-8 path whose glob match cannot be trusted.
    if paths.iter().any(|path| path.contains('\u{FFFD}')) {
        return ChangedPaths::Unknown("a changed path is not valid UTF-8".to_string());
    }
    ChangedPaths::Known(paths)
}

/// Why a gate runs again.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RunReason {
    UserGate,
    Unnamed,
    Undeclared,
    DuplicateName,
    ConfigChanged,
    ChangesUnknown(String),
    Matched(String),
}

impl fmt::Display for RunReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UserGate => write!(f, "user gate"),
            Self::Unnamed => write!(f, "unnamed"),
            Self::Undeclared => write!(f, "declares no paths"),
            Self::DuplicateName => write!(f, "name is not unique"),
            Self::ConfigChanged => write!(f, "{PROJECT_CONFIG_PATH} changed"),
            Self::ChangesUnknown(why) => write!(f, "changes unknown: {why}"),
            Self::Matched(path) => write!(f, "{path} changed"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Run(RunReason),
    Skip,
}

/// Decide whether a gate runs again after the target advanced.
pub(crate) fn decide(
    source: HookSource,
    name: Option<&str>,
    paths: &GatePaths,
    changed: &ChangedPaths,
) -> Decision {
    if source == HookSource::User {
        return Decision::Run(RunReason::UserGate);
    }
    let Some(name) = name else {
        return Decision::Run(RunReason::Unnamed);
    };
    if paths.duplicate.contains(name) {
        return Decision::Run(RunReason::DuplicateName);
    }
    if !paths.declared.contains_key(name) {
        return Decision::Run(RunReason::Undeclared);
    }
    let changed = match changed {
        ChangedPaths::Unknown(why) => return Decision::Run(RunReason::ChangesUnknown(why.clone())),
        ChangedPaths::Known(changed) => changed,
    };
    if changed.contains(PROJECT_CONFIG_PATH) {
        return Decision::Run(RunReason::ConfigChanged);
    }
    match paths.first_match(name, changed) {
        Some(path) => Decision::Run(RunReason::Matched(path)),
        None => Decision::Skip,
    }
}

/// What to do with each named project gate on one pass.
///
/// A gate absent from the plan always runs: the first pass has an empty plan.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    decisions: BTreeMap<String, Decision>,
}

impl Plan {
    /// Whether the command should run.
    pub(crate) fn keeps(&self, source: HookSource, name: Option<&str>) -> bool {
        if source == HookSource::User {
            return true;
        }
        let Some(name) = name else { return true };
        !matches!(self.decisions.get(name), Some(Decision::Skip))
    }

    fn skipped(&self) -> Vec<&str> {
        self.decisions
            .iter()
            .filter(|(_, decision)| **decision == Decision::Skip)
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// How many gate commands the plan skips.
    pub(crate) fn skipped_count(&self) -> usize {
        self.skipped().len()
    }

    /// One line naming what is skipped and what re-runs, or `None` on the first pass.
    pub(crate) fn summary(&self) -> Option<String> {
        if self.decisions.is_empty() {
            return None;
        }
        let skipped = self.skipped();
        let rerun: Vec<String> = self
            .decisions
            .iter()
            .filter_map(|(name, decision)| match decision {
                Decision::Run(reason) => Some(format!("{name} ({reason})")),
                Decision::Skip => None,
            })
            .collect();
        let mut parts = Vec::new();
        if !skipped.is_empty() {
            parts.push(format!(
                "skipping {} (no changed path matches its declared paths)",
                skipped.join(", ")
            ));
        }
        if !rerun.is_empty() {
            parts.push(format!("re-running {}", rerun.join(", ")));
        }
        (!parts.is_empty()).then(|| format!("Pre-merge gates: {}", parts.join("; ")))
    }
}

/// The only part of the target's project config that re-gating reads. Other keys
/// are ignored so an unrelated schema problem on the target cannot block a merge.
#[derive(Deserialize, Default)]
struct TargetPaths {
    #[serde(default, rename = "pre-merge-paths")]
    pre_merge_paths: BTreeMap<String, Vec<String>>,
}

/// The `[pre-merge-paths]` table committed at `rev`.
///
/// A commit without `.config/wt.toml`, or a config without the section, yields
/// an empty table: nothing is skippable. A config that exists but cannot be
/// parsed is an error, never an empty table, so a typo cannot silently turn the
/// feature off.
fn read_target_declarations(
    repo: &Repository,
    target: &str,
    rev: &str,
) -> anyhow::Result<BTreeMap<String, Vec<String>>> {
    // Root-relative object spec: works from any linked worktree.
    let spec = format!("{rev}:{PROJECT_CONFIG_PATH}");
    if !repo.run_command_check(&["cat-file", "-e", &spec])? {
        return Ok(BTreeMap::new());
    }
    let contents = repo.run_command(&["cat-file", "blob", &spec])?;
    let parsed: TargetPaths = toml::from_str(&contents).with_context(|| {
        format!(
            "[pre-merge-paths] could not be read from origin/{target} ({spec}). Fix \
{PROJECT_CONFIG_PATH} on the target branch"
        )
    })?;
    Ok(parsed.pre_merge_paths)
}

/// The commit pair each gate last ran on: (origin target, branch head).
type RanOn = (String, String);

/// Tracks which head each project gate last ran on within one `wt merge`.
///
/// Nothing is kept across invocations: the first pass of every `wt merge` runs
/// every gate.
pub(crate) struct GateLedger {
    paths: GatePaths,
    /// Names of the project pre-merge gates (`None` for unnamed), in declaration
    /// order, as the branch defines them.
    project_gates: Vec<Option<String>>,
    /// The named ones of `project_gates`.
    gate_names: Vec<String>,
    /// The target commit `paths` was read from.
    paths_from: Option<String>,
    /// Warnings already shown, so a reload does not repeat them.
    warned: BTreeSet<String>,
    last_ran: BTreeMap<String, RanOn>,
}

impl GateLedger {
    /// Read the project's pre-merge gates. Nothing is skippable until
    /// [`Self::load_declarations`] reads `[pre-merge-paths]` from the target.
    pub(crate) fn load(repo: &Repository) -> anyhow::Result<Self> {
        let config = repo.load_project_config()?.unwrap_or_default();
        let project_gates: Vec<Option<String>> = config
            .hooks
            .pre_merge
            .iter()
            .flat_map(|hook| hook.commands())
            .map(|command| command.name.clone())
            .collect();
        let gate_names = project_gates.iter().flatten().cloned().collect();
        Ok(Self {
            paths: GatePaths::default(),
            project_gates,
            gate_names,
            paths_from: None,
            warned: BTreeSet::new(),
            last_ran: BTreeMap::new(),
        })
    }

    /// Read and validate `[pre-merge-paths]` from the target commit `base`
    /// (`origin/<target>` as HEAD contains it). `None` clears the table, so
    /// nothing is skippable. Returns warnings not shown before; a malformed
    /// table is an error.
    pub(crate) fn load_declarations(
        &mut self,
        repo: &Repository,
        target: &str,
        base: Option<&str>,
    ) -> anyhow::Result<Vec<String>> {
        let Some(base) = base else {
            self.paths = GatePaths::default();
            self.paths_from = None;
            return Ok(Vec::new());
        };
        if self.paths_from.as_deref() == Some(base) {
            return Ok(Vec::new());
        }
        let declarations = read_target_declarations(repo, target, base)?;
        let (paths, warnings) =
            GatePaths::load(&declarations, &self.project_gates).with_context(|| {
                format!(
                    "[pre-merge-paths] in origin/{target} ({base}:{PROJECT_CONFIG_PATH}) is \
invalid. Fix {PROJECT_CONFIG_PATH} on the target branch"
                )
            })?;
        self.paths = paths;
        self.paths_from = Some(base.to_string());
        Ok(warnings
            .into_iter()
            .filter(|warning| self.warned.insert(warning.clone()))
            .collect())
    }

    /// Plan the pass that is about to run on `head`, with `base` the
    /// `origin/<target>` commit `head` contains (`None` when that cannot be
    /// established). The first pass plans nothing: every gate runs.
    pub(crate) fn plan(&self, repo: &Repository, base: Option<&str>, head: &str) -> Plan {
        if self.last_ran.is_empty() {
            return Plan::default();
        }
        let mut cache: BTreeMap<&RanOn, ChangedPaths> = BTreeMap::new();
        let mut decisions = BTreeMap::new();
        for name in &self.gate_names {
            if decisions.contains_key(name) {
                continue;
            }
            let changed = match (self.paths.declared.contains_key(name), base) {
                (false, _) => ChangedPaths::Unknown(String::new()),
                (true, None) => ChangedPaths::Unknown("origin's base is unknown".to_string()),
                (true, Some(base)) => match self.last_ran.get(name) {
                    None => ChangedPaths::Unknown("the gate has not run yet".to_string()),
                    Some(ran) => cache
                        .entry(ran)
                        .or_insert_with(|| changed_since_last_run(repo, &ran.0, &ran.1, base, head))
                        .clone(),
                },
            };
            let decision = decide(HookSource::Project, Some(name), &self.paths, &changed);
            decisions.insert(name.clone(), decision);
        }
        Plan { decisions }
    }

    /// Record that every gate `plan` did not skip ran on `commit`, with `base`
    /// the origin commit it contained. A skipped gate keeps its older entry, so
    /// the next pass measures from where it really ran.
    pub(crate) fn record(&mut self, plan: &Plan, base: Option<&str>, commit: &str) {
        for name in &self.gate_names {
            if matches!(plan.decisions.get(name), Some(Decision::Skip)) {
                continue;
            }
            match base {
                Some(base) => {
                    self.last_ran
                        .insert(name.clone(), (base.to_string(), commit.to_string()));
                }
                None => {
                    self.last_ran.remove(name);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decls(entries: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        entries
            .iter()
            .map(|(name, globs)| {
                (
                    name.to_string(),
                    globs.iter().map(|g| g.to_string()).collect(),
                )
            })
            .collect()
    }

    fn gates(names: &[Option<&str>]) -> Vec<Option<String>> {
        names.iter().map(|n| n.map(str::to_string)).collect()
    }

    fn load(entries: &[(&str, &[&str])]) -> GatePaths {
        let names: Vec<Option<&str>> = entries.iter().map(|(n, _)| Some(*n)).collect();
        GatePaths::load(&decls(entries), &gates(&names)).unwrap().0
    }

    fn known(paths: &[&str]) -> ChangedPaths {
        ChangedPaths::Known(paths.iter().map(|p| p.to_string()).collect())
    }

    #[test]
    fn directory_pattern_covers_everything_below_it() {
        let p = load(&[("w", &["worker"])]);
        assert!(p.matches("w", "worker/a/b.ts"));
        assert!(p.matches("w", "worker"));
        assert!(!p.matches("w", "workers/x"));
    }

    #[test]
    fn double_star_and_exact_file_patterns() {
        let p = load(&[("w", &["worker/**", "lib/services.toml"])]);
        assert!(p.matches("w", "worker/a/b.ts"));
        assert!(p.matches("w", "lib/services.toml"));
        assert!(!p.matches("w", "lib/other.toml"));
        assert!(!p.matches("w", "docs/worker/a.ts"));
    }

    #[test]
    fn matching_ignores_case_so_a_case_insensitive_checkout_reruns() {
        let p = load(&[("w", &["worker/**", "lib/services.toml"])]);
        assert!(p.matches("w", "Worker/a.ts"));
        assert!(p.matches("w", "LIB/Services.toml"));
        let changed: BTreeSet<String> = ["Worker/a.ts".to_string()].into();
        assert_eq!(
            decide(
                HookSource::Project,
                Some("w"),
                &p,
                &ChangedPaths::Known(changed)
            ),
            Decision::Run(RunReason::Matched("Worker/a.ts".to_string()))
        );
    }

    #[test]
    fn single_star_does_not_cross_directories() {
        let p = load(&[("w", &["*.md"])]);
        assert!(p.matches("w", "README.md"));
        assert!(!p.matches("w", "docs/readme.md"));
    }

    #[test]
    fn trailing_slash_is_a_directory_pattern() {
        let p = load(&[("w", &["worker/"])]);
        assert!(p.matches("w", "worker/a.ts"));
    }

    #[test]
    fn malformed_declarations_are_errors_naming_gate_and_pattern() {
        for bad in [
            "",
            "[",
            "/abs",
            "a/../b",
            "!x",
            ":(exclude)x",
            "./x",
            "C:/x",
        ] {
            let err = GatePaths::load(&decls(&[("g", &[bad])]), &gates(&[Some("g")]))
                .unwrap_err()
                .to_string();
            assert!(err.contains("`g`"), "{bad}: {err}");
        }
        let err = GatePaths::load(&decls(&[("g", &[])]), &gates(&[Some("g")]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("empty list"), "{err}");
    }

    #[test]
    fn declaration_without_a_gate_warns() {
        let (_, warnings) =
            GatePaths::load(&decls(&[("nope", &["x"])]), &gates(&[Some("g"), None])).unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("`nope`"), "{warnings:?}");
    }

    #[test]
    fn decide_skips_only_a_declared_unmatched_project_gate() {
        let (p, _) = GatePaths::load(
            &decls(&[("w", &["worker/**"]), ("twice", &["x"])]),
            &gates(&[Some("w"), Some("twice"), Some("twice"), Some("other"), None]),
        )
        .unwrap();
        let docs = known(&["docs/a.md"]);
        let d = |source, name| decide(source, name, &p, &docs);

        assert_eq!(d(HookSource::Project, Some("w")), Decision::Skip);
        assert_eq!(
            d(HookSource::User, Some("w")),
            Decision::Run(RunReason::UserGate)
        );
        assert_eq!(
            d(HookSource::Project, None),
            Decision::Run(RunReason::Unnamed)
        );
        assert_eq!(
            d(HookSource::Project, Some("other")),
            Decision::Run(RunReason::Undeclared)
        );
        assert_eq!(
            d(HookSource::Project, Some("twice")),
            Decision::Run(RunReason::DuplicateName)
        );
    }

    #[test]
    fn decide_reruns_on_match_config_change_or_unknown_changes() {
        let p = load(&[("w", &["worker/**"])]);
        let run = |changed: &ChangedPaths| decide(HookSource::Project, Some("w"), &p, changed);

        assert_eq!(
            run(&known(&["docs/a.md", "worker/a.ts"])),
            Decision::Run(RunReason::Matched("worker/a.ts".to_string()))
        );
        assert_eq!(
            run(&known(&[PROJECT_CONFIG_PATH])),
            Decision::Run(RunReason::ConfigChanged)
        );
        assert!(matches!(
            run(&ChangedPaths::Unknown("x".to_string())),
            Decision::Run(RunReason::ChangesUnknown(_))
        ));
        assert_eq!(run(&known(&[])), Decision::Skip);
    }

    #[test]
    fn parse_changed_splits_on_nul_and_drops_empties() {
        assert_eq!(
            parse_changed("a/b.txt\0c d.txt\0\0"),
            known(&["a/b.txt", "c d.txt"])
        );
        assert_eq!(parse_changed(""), known(&[]));
    }

    #[test]
    fn parse_changed_distrusts_non_utf8_paths() {
        assert!(matches!(
            parse_changed("ok.txt\0bad\u{FFFD}.txt\0"),
            ChangedPaths::Unknown(_)
        ));
    }

    #[test]
    fn union_is_unknown_when_either_side_is() {
        let unknown = || ChangedPaths::Unknown("x".to_string());
        assert_eq!(known(&["a"]).union(known(&["b"])), known(&["a", "b"]));
        assert!(matches!(
            known(&["a"]).union(unknown()),
            ChangedPaths::Unknown(_)
        ));
        assert!(matches!(
            unknown().union(known(&["a"])),
            ChangedPaths::Unknown(_)
        ));
    }

    #[test]
    fn plan_keeps_everything_but_skipped_project_gates() {
        let mut decisions = BTreeMap::new();
        decisions.insert("skipped".to_string(), Decision::Skip);
        decisions.insert(
            "rerun".to_string(),
            Decision::Run(RunReason::Matched("worker/a".to_string())),
        );
        let plan = Plan { decisions };

        assert!(!plan.keeps(HookSource::Project, Some("skipped")));
        assert!(
            plan.keeps(HookSource::User, Some("skipped")),
            "user gates never skip"
        );
        assert!(
            plan.keeps(HookSource::Project, None),
            "unnamed gates never skip"
        );
        assert!(plan.keeps(HookSource::Project, Some("rerun")));
        assert!(
            plan.keeps(HookSource::Project, Some("unknown")),
            "unknown runs"
        );
        assert_eq!(plan.skipped_count(), 1);
        let summary = plan.summary().unwrap();
        assert!(summary.contains("skipping skipped"), "{summary}");
        assert!(
            summary.contains("re-running rerun (worker/a changed)"),
            "{summary}"
        );
        assert_eq!(Plan::default().summary(), None);
    }
    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let mut cmd = worktrunk::shell_exec::Cmd::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args.iter().copied())
            .current_dir(dir);
        // An inherited repository-selecting variable would redirect the
        // fixture's commits into the caller's repository.
        for var in worktrunk::shell_exec::INHERITED_GIT_REPO_ENV_VARS {
            cmd = cmd.env_remove(var);
        }
        let out = cmd.run().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// A repository with one commit per `(path, content)` entry; returns the
    /// repository handle and each commit id in order.
    fn repo_with_commits(files: &[&str]) -> (tempfile::TempDir, Repository, Vec<String>) {
        // `Repository::at` below runs git through `Cmd`, which would re-apply an
        // inherited `GIT_DIR` (e.g. when run from a git hook).
        worktrunk::testing::isolate_git_env();
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        let mut commits = Vec::new();
        for file in files {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, file).unwrap();
            git(dir.path(), &["add", "-A"]);
            git(dir.path(), &["commit", "-q", "-m", file]);
            commits.push(git(dir.path(), &["rev-parse", "HEAD"]));
        }
        let repo = Repository::at(dir.path()).unwrap();
        (dir, repo, commits)
    }

    /// A repository with one commit per entry, each committing `(path, content)`
    /// pairs; returns the repository handle and each commit id in order.
    fn repo_with_files(
        commits: &[&[(&str, &str)]],
    ) -> (tempfile::TempDir, Repository, Vec<String>) {
        worktrunk::testing::isolate_git_env();
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        let mut ids = Vec::new();
        for (index, files) in commits.iter().enumerate() {
            for (file, content) in *files {
                let path = dir.path().join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, content).unwrap();
            }
            git(dir.path(), &["add", "-A"]);
            git(
                dir.path(),
                &["commit", "-q", "--allow-empty", "-m", &index.to_string()],
            );
            ids.push(git(dir.path(), &["rev-parse", "HEAD"]));
        }
        let repo = Repository::at(dir.path()).unwrap();
        (dir, repo, ids)
    }

    const WORKER_CONFIG: &str = "pre-merge = \"x\"\n\n[pre-merge-paths]\nw = [\"worker/**\"]\n";

    fn gate_ledger(names: &[Option<&str>]) -> GateLedger {
        GateLedger {
            paths: GatePaths::default(),
            project_gates: gates(names),
            gate_names: names.iter().flatten().map(|n| n.to_string()).collect(),
            paths_from: None,
            warned: BTreeSet::new(),
            last_ran: BTreeMap::new(),
        }
    }

    #[test]
    fn read_target_declarations_reads_the_committed_section() {
        let (_dir, repo, commits) = repo_with_files(&[&[(PROJECT_CONFIG_PATH, WORKER_CONFIG)]]);
        let declared = read_target_declarations(&repo, "main", &commits[0]).unwrap();
        assert_eq!(declared, decls(&[("w", &["worker/**"])]));
    }

    #[test]
    fn read_target_declarations_missing_file_or_section_is_empty() {
        let (_dir, repo, commits) = repo_with_files(&[
            &[("a.txt", "a")],
            &[(PROJECT_CONFIG_PATH, "pre-merge = \"x\"\n")],
        ]);
        assert!(
            read_target_declarations(&repo, "main", &commits[0])
                .unwrap()
                .is_empty()
        );
        assert!(
            read_target_declarations(&repo, "main", &commits[1])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn read_target_declarations_syntax_error_is_err() {
        let (_dir, repo, commits) =
            repo_with_files(&[&[(PROJECT_CONFIG_PATH, "[pre-merge-paths\n")]]);
        let err = format!(
            "{:#}",
            read_target_declarations(&repo, "main", &commits[0]).unwrap_err()
        );
        assert!(err.contains("pre-merge-paths"), "{err}");
        assert!(err.contains("origin/main"), "{err}");
    }

    #[test]
    fn read_target_declarations_non_table_section_is_err() {
        let (_dir, repo, commits) =
            repo_with_files(&[&[(PROJECT_CONFIG_PATH, "pre-merge-paths = \"worker\"\n")]]);
        assert!(read_target_declarations(&repo, "main", &commits[0]).is_err());
    }

    #[test]
    fn load_declarations_reads_the_commit_not_the_working_tree() {
        let (dir, repo, commits) = repo_with_files(&[&[(PROJECT_CONFIG_PATH, WORKER_CONFIG)]]);
        // An uncommitted narrowing, as a branch edit would be.
        std::fs::write(
            dir.path().join(PROJECT_CONFIG_PATH),
            "[pre-merge-paths]\nw = [\"nothing/**\"]\n",
        )
        .unwrap();
        let mut ledger = gate_ledger(&[Some("w")]);
        ledger
            .load_declarations(&repo, "main", Some(&commits[0]))
            .unwrap();
        assert!(ledger.paths.matches("w", "worker/a.ts"));
        assert!(!ledger.paths.matches("w", "nothing/a.ts"));
    }

    #[test]
    fn load_declarations_none_clears_and_warnings_are_shown_once() {
        let config = "[pre-merge-paths]\nnope = [\"x\"]\n";
        let (_dir, repo, commits) =
            repo_with_files(&[&[(PROJECT_CONFIG_PATH, config)], &[("a.txt", "a")]]);
        let mut ledger = gate_ledger(&[Some("w")]);
        let first = ledger
            .load_declarations(&repo, "main", Some(&commits[0]))
            .unwrap();
        assert_eq!(first.len(), 1, "{first:?}");
        let again = ledger
            .load_declarations(&repo, "main", Some(&commits[1]))
            .unwrap();
        assert!(again.is_empty(), "same warning is not repeated: {again:?}");

        ledger.paths = load(&[("w", &["worker/**"])]);
        ledger.load_declarations(&repo, "main", None).unwrap();
        assert!(ledger.paths.declared.is_empty());
        assert_eq!(ledger.paths_from, None);
    }

    #[test]
    fn load_declarations_propagates_an_invalid_table() {
        let (_dir, repo, commits) =
            repo_with_files(&[&[(PROJECT_CONFIG_PATH, "[pre-merge-paths]\nw = []\n")]]);
        let mut ledger = gate_ledger(&[Some("w")]);
        let err = format!(
            "{:#}",
            ledger
                .load_declarations(&repo, "main", Some(&commits[0]))
                .unwrap_err()
        );
        assert!(err.contains("empty list"), "{err}");
        assert!(err.contains("origin/main"), "{err}");
        assert!(err.contains(&commits[0]), "{err}");
    }

    #[test]
    fn load_declarations_target_without_a_section_skips_nothing() {
        let (_dir, repo, commits) = repo_with_files(&[&[(PROJECT_CONFIG_PATH, "x = 1\n")]]);
        let mut ledger = gate_ledger(&[Some("w")]);
        ledger
            .load_declarations(&repo, "main", Some(&commits[0]))
            .unwrap();
        let known = known(&["docs/a.md"]);
        assert_eq!(
            decide(HookSource::Project, Some("w"), &ledger.paths, &known),
            Decision::Run(RunReason::Undeclared)
        );
    }

    fn new_ledger(entries: &[(&str, &[&str])]) -> GateLedger {
        GateLedger {
            paths: load(entries),
            project_gates: entries.iter().map(|(n, _)| Some(n.to_string())).collect(),
            gate_names: entries.iter().map(|(n, _)| n.to_string()).collect(),
            paths_from: None,
            warned: BTreeSet::new(),
            last_ran: BTreeMap::new(),
        }
    }

    #[test]
    fn plan_reruns_a_declared_gate_when_origin_base_is_unknown() {
        let (_dir, repo, commits) = repo_with_commits(&["a.txt"]);
        let mut ledger = new_ledger(&[("w", &["worker/**"])]);
        ledger
            .last_ran
            .insert("w".to_string(), (commits[0].clone(), commits[0].clone()));
        let plan = ledger.plan(&repo, None, &commits[0]);
        assert!(plan.keeps(HookSource::Project, Some("w")));
        assert_eq!(plan.skipped_count(), 0);
        assert!(matches!(
            plan.decisions.get("w"),
            Some(Decision::Run(RunReason::ChangesUnknown(_)))
        ));
    }

    #[test]
    fn record_without_a_base_forgets_the_gate_so_it_reruns() {
        let (_dir, repo, commits) = repo_with_commits(&["a.txt", "docs/b.md"]);
        let mut ledger = new_ledger(&[("w", &["worker/**"])]);
        ledger.record(&Plan::default(), Some(&commits[0]), &commits[0]);
        assert!(ledger.last_ran.contains_key("w"));

        ledger.record(&Plan::default(), None, &commits[1]);
        assert!(ledger.last_ran.is_empty(), "base=None must drop the entry");

        // Keep `x` (skipped, so untouched) to make the plan real; the gate whose
        // entry was removed must re-run.
        let mut two = ledger_two(&commits[0]);
        let skip_x = Plan {
            decisions: BTreeMap::from([("x".to_string(), Decision::Skip)]),
        };
        two.record(&skip_x, None, &commits[1]);
        assert!(!two.last_ran.contains_key("w"));
        assert!(two.last_ran.contains_key("x"));
        let plan = two.plan(&repo, Some(&commits[0]), &commits[1]);
        assert!(plan.keeps(HookSource::Project, Some("w")));
        assert!(matches!(
            plan.decisions.get("w"),
            Some(Decision::Run(RunReason::ChangesUnknown(_)))
        ));
        assert_eq!(plan.decisions.get("x"), Some(&Decision::Skip));
    }

    /// Gates `w` and `x`, both ran on `commit`; used to keep the plan non-empty.
    fn ledger_two(commit: &str) -> GateLedger {
        let mut ledger = new_ledger(&[("w", &["worker/**"]), ("x", &["xdir/**"])]);
        ledger.record(&Plan::default(), Some(commit), commit);
        ledger
    }

    #[test]
    fn record_stores_the_pre_gate_head_so_a_gate_commit_is_seen_next_pass() {
        // c0 base, c1 head the gates ran on, c2 a commit a gate made.
        let (_dir, repo, commits) =
            repo_with_commits(&["a.txt", "docs/b.md", "worker/gate-made.ts"]);
        let (base, pre_gate, post_gate) = (&commits[0], &commits[1], &commits[2]);

        let mut ledger = new_ledger(&[("w", &["worker/**"])]);
        ledger.record(&Plan::default(), Some(base), pre_gate);
        let plan = ledger.plan(&repo, Some(base), post_gate);
        assert_eq!(
            plan.decisions.get("w"),
            Some(&Decision::Run(RunReason::Matched(
                "worker/gate-made.ts".to_string()
            )))
        );

        // Witness for the bug: recording the post-gate head hides the commit.
        let mut wrong = new_ledger(&[("w", &["worker/**"])]);
        wrong.record(&Plan::default(), Some(base), post_gate);
        let plan = wrong.plan(&repo, Some(base), post_gate);
        assert_eq!(plan.decisions.get("w"), Some(&Decision::Skip));
    }
}
