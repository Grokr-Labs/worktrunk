use anyhow::Context;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::process::Stdio;
use worktrunk::git::{HookType, Repository};
use worktrunk::path::{format_path_for_display, sanitize_for_filename};
use worktrunk::utils::epoch_now;

use crate::commands::hook_filter::HookSource;

// ==================== Hook Log Specification ====================

/// Internal worktrunk operations that produce log files.
///
/// These are operations performed by worktrunk itself (not user-defined hooks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumString, strum::Display, strum::EnumIter)]
#[strum(serialize_all = "kebab-case")]
pub enum InternalOp {
    /// Background worktree removal (`wt remove` in background mode)
    Remove,
    /// Background cleanup of stale entries in `.git/wt/trash/`
    TrashSweep,
}

/// Specification for a hook log file.
///
/// This is the single source of truth for hook log file paths.
/// Used by log creation in `spawn_detached` to place background hook output.
///
/// # Log file layout
///
/// Hook commands produce logs at: `{branch}/{source}/{hook-type}/{name}.log`
/// - Example: `feature/user/post-start/server.log`
///
/// Internal operations produce logs at: `{branch}/internal/{op}.log`
/// - Example: `feature/internal/remove.log`
///
/// Branch and hook names are sanitized for filesystem safety via
/// `sanitize_for_filename`. Already-safe names pass through unchanged; names
/// containing invalid characters have them replaced and a short
/// collision-avoidance hash appended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookLog {
    /// Hook command log: `{branch}/{source}/{hook-type}/{name}.log`
    Hook {
        source: HookSource,
        hook_type: HookType,
        name: String,
    },
    /// Internal operation log: `{branch}/internal/{op}.log`
    Internal(InternalOp),
}

impl HookLog {
    /// Create a hook command log specification.
    pub fn hook(source: HookSource, hook_type: HookType, name: impl Into<String>) -> Self {
        Self::Hook {
            source,
            hook_type,
            name: name.into(),
        }
    }

    /// Create an internal operation log specification.
    pub fn internal(op: InternalOp) -> Self {
        Self::Internal(op)
    }

    /// Generate the full log path for a branch in the given log directory.
    ///
    /// Builds the nested path under `{log_dir}/{sanitized-branch}/...`.
    /// Parent directories must be created by the caller (see `create_detach_log`).
    pub fn path(&self, log_dir: &Path, branch: &str) -> PathBuf {
        let branch_dir = log_dir.join(sanitize_for_filename(branch));
        match self {
            HookLog::Hook {
                source,
                hook_type,
                name,
            } => branch_dir
                .join(source.to_string())
                .join(hook_type.to_string())
                .join(format!("{}.log", sanitize_for_filename(name))),
            HookLog::Internal(op) => branch_dir.join("internal").join(format!("{op}.log")),
        }
    }
}

/// Get the separator needed before closing brace in POSIX shell command grouping.
/// Returns empty string if command already ends with newline or semicolon.
fn posix_command_separator(command: &str) -> &'static str {
    if command.ends_with('\n') || command.ends_with(';') {
        ""
    } else {
        ";"
    }
}

/// Create the log directory and file for a detached process.
///
/// Returns `(log_path, log_file)`. Shared by `spawn_detached` and
/// `spawn_detached_exec`.
fn create_detach_log(
    repo: &Repository,
    branch: &str,
    hook_log: &HookLog,
) -> anyhow::Result<(PathBuf, fs::File)> {
    let log_dir = repo.wt_logs_dir();
    let log_path = hook_log.path(&log_dir, branch);

    // Create the full ancestor chain (e.g., {log_dir}/{branch}/{source}/{hook-type}/).
    // log_path always has a parent here because HookLog::path() always appends at
    // least one segment beyond log_dir.
    let parent = log_path
        .parent()
        .expect("HookLog::path always includes a parent");
    fs::create_dir_all(parent).with_context(|| {
        format!(
            "Failed to create log directory {}",
            format_path_for_display(parent)
        )
    })?;

    let log_file = fs::File::create(&log_path).with_context(|| {
        format!(
            "Failed to create log file {}",
            format_path_for_display(&log_path)
        )
    })?;

    Ok((log_path, log_file))
}

/// Test-harness knob for detached spawn priority: when set to `"1"`, internal
/// detached operations (background removal, trash sweep) run at normal
/// priority so integration tests polling for their completion are not starved
/// by the lowered-priority policy (`taskpolicy -b` on macOS, `nice`/`ionice`
/// on Linux) on loaded hosts. Unset in production: internal ops keep the
/// lowered priority. Matches the `WORKTRUNK_TEST_*` convention read by
/// production code paths (see `WORKTRUNK_TEST_SKIP_URL_HEALTH_CHECK`,
/// `WORKTRUNK_TEST_DELAYED_STREAM_MS`).
#[cfg(unix)]
const NORMAL_PRIORITY_ENV: &str = "WORKTRUNK_TEST_NORMAL_PRIORITY";

/// Decide whether a detached spawn runs at lowered priority.
///
/// Internal operations (`HookLog::Internal`) run at lowered priority so their
/// I/O and CPU don't compete with user-visible work; user hooks stay at
/// normal priority. Reads [`NORMAL_PRIORITY_ENV`] (the test-harness knob)
/// directly, so the function unit tests exercise is the one on the live
/// `spawn_detached`/`spawn_detached_exec` path: exactly `"1"` keeps internal
/// ops at normal priority. The knob only ever raises priority — any other
/// value (or unset) preserves the default, so there is no accidental opt-out.
#[cfg(unix)]
fn internal_op_low_priority(hook_log: &HookLog) -> bool {
    let knob = std::env::var(NORMAL_PRIORITY_ENV);
    matches!(hook_log, HookLog::Internal(_)) && knob.ok().as_deref() != Some("1")
}

/// Build the fully-configured `Command` that [`spawn_detached_unix`] spawns and
/// waits on: always plain `sh -c <script>`, output redirected to `log_file`, in
/// its own process group.
///
/// When [`internal_op_low_priority`] says so, the lowered-priority policy
/// rides inside the script on the backgrounded job only
/// ([`build_detached_shell_command`]). The shell wt waits on is never lowered:
/// under heavy load a lowered shell can be starved before it reaches its `&`,
/// stalling the wait (brw-6ykybd).
///
/// This is the only place the shell spawn path constructs its `Command`, and it
/// takes the [`HookLog`] rather than a flag, so neither this function nor its
/// caller can hardcode the priority decision. Tests assert on this exact
/// `Command` — the one the spawn runs.
#[cfg(unix)]
fn detached_shell_spawn(
    worktree_path: &Path,
    command: &str,
    context_json: Option<&str>,
    log_file: fs::File,
    hook_log: &HookLog,
) -> anyhow::Result<Command> {
    use std::os::unix::process::CommandExt;

    let shell_cmd = build_detached_shell_command(
        command,
        context_json,
        worktrunk::priority::wrapper_argv(internal_op_low_priority(hook_log)),
    );
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(&shell_cmd);

    // Detachment via process_group(0): puts the spawned shell in its own process
    // group. When the controlling PTY closes, SIGHUP goes to the foreground
    // process group; being in a different group, the child does not receive it.
    cmd.current_dir(worktree_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(
            log_file
                .try_clone()
                .context("Failed to clone log file handle")?,
        ))
        .stderr(Stdio::from(log_file))
        .process_group(0); // New process group, not in PTY's foreground group
    // Prevent hooks from writing to the directive file
    worktrunk::shell_exec::scrub_directive_env_vars(&mut cmd);
    Ok(cmd)
}

/// Build the fully-configured `Command` that [`spawn_detached_exec_unix`]
/// spawns: `program` under the lowered-priority policy when
/// [`internal_op_low_priority`] says so, a stdin pipe for the caller's bytes,
/// output redirected to `log_file`, in its own process group.
///
/// The spawn path's only construction point, taking the [`HookLog`] rather than
/// a flag. See [`worktrunk::priority`] for the policy rationale.
#[cfg(unix)]
fn detached_exec_spawn(
    worktree_path: &Path,
    program: &Path,
    args: &[&str],
    log_file: fs::File,
    hook_log: &HookLog,
) -> anyhow::Result<Command> {
    use std::os::unix::process::CommandExt;

    let mut cmd = worktrunk::priority::command(program, internal_op_low_priority(hook_log));
    cmd.args(args)
        .current_dir(worktree_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(
            log_file
                .try_clone()
                .context("Failed to clone log file handle")?,
        ))
        .stderr(Stdio::from(log_file))
        .process_group(0);
    // Prevent hooks from writing to the directive file
    worktrunk::shell_exec::scrub_directive_env_vars(&mut cmd);
    Ok(cmd)
}

/// Spawn a detached background process with output redirected to a log file.
///
/// The process will be fully detached from the parent:
/// - On Unix: uses `process_group(0)` to create a new process group (survives PTY closure)
/// - On Windows: uses `CREATE_NEW_PROCESS_GROUP` to detach from console
///
/// Internal ops (`HookLog::Internal`) lower the priority of the backgrounded
/// command only — the wrapper shell that this function waits on always runs
/// at normal priority (see [`build_detached_shell_command`]) — so their I/O
/// and CPU don't compete with user-visible work. User hooks run at normal
/// priority.
///
/// Logs are centralized in the main worktree's `.git/wt/logs/` directory.
pub fn spawn_detached(
    repo: &Repository,
    worktree_path: &Path,
    command: &str,
    branch: &str,
    hook_log: &HookLog,
    context_json: Option<&str>,
) -> anyhow::Result<std::path::PathBuf> {
    let (log_path, log_file) = create_detach_log(repo, branch, hook_log)?;

    log::debug!(
        "$ {} (detached, logging to {})",
        command,
        log_path.file_name().unwrap_or_default().to_string_lossy()
    );

    #[cfg(unix)]
    {
        spawn_detached_unix(worktree_path, command, log_file, context_json, hook_log)?;
    }

    #[cfg(windows)]
    {
        spawn_detached_windows(worktree_path, command, log_file, context_json)?;
    }

    Ok(log_path)
}

/// Build the `sh -c` script for a detached background process.
///
/// Wraps `command` in braces so the trailing `&` backgrounds the whole
/// compound statement, optionally piping `context_json` to its stdin via
/// `printf`.
///
/// When `prefix` is non-empty (the [`worktrunk::priority::wrapper_argv`]
/// policy argv), the full command runs in a nested `sh -c` under the prefix:
/// only the backgrounded job is lowered, while the outer shell that
/// [`spawn_detached_unix`] waits on runs at normal priority. Under heavy
/// load a lowered shell can be starved indefinitely before it even reaches
/// the `&` (brw-6ykybd), and wt blocks on that wait. With an empty prefix
/// (user hooks, or non-lowering) the output is byte-for-byte the historical
/// form.
#[cfg(unix)]
fn build_detached_shell_command(
    command: &str,
    context_json: Option<&str>,
    prefix: &[&str],
) -> String {
    // Build the command, optionally piping JSON context to stdin
    let full_command = match context_json {
        Some(json) => {
            // Use printf to pipe JSON to the command's stdin
            // printf is more portable than echo for arbitrary content
            // Wrap command in braces to ensure proper grouping with &&, ||, etc.
            format!(
                "printf '%s' {} | {{ {}{} }}",
                shell_escape::escape(json.into()),
                command,
                posix_command_separator(command)
            )
        }
        None => command.to_string(),
    };

    // Wrap in braces so `&` backgrounds the entire compound command.
    // Without braces, `cmd1 && cmd2; cmd3 &` parses as two statements:
    // `cmd1 && cmd2` (foreground) then `cmd3 &` (background) — the semicolon
    // has lower precedence than `&`, so only the last segment is backgrounded.
    let backgrounded = if prefix.is_empty() {
        full_command
    } else {
        // Lower the backgrounded job only: run the full command in a nested
        // `sh -c` under the policy prefix. The prefix elements are policy
        // constants without shell metacharacters; the full command is
        // single-quoted (shell-escape closes and reopens the quote around any
        // embedded `'`), so the inner shell re-parses it unchanged.
        format!(
            "{} sh -c {}",
            prefix.join(" "),
            shell_escape::escape(full_command.into())
        )
    };

    format!(
        "{{ {}{} }} &",
        backgrounded,
        posix_command_separator(&backgrounded)
    )
}

#[cfg(unix)]
fn spawn_detached_unix(
    worktree_path: &Path,
    command: &str,
    log_file: fs::File,
    context_json: Option<&str>,
    hook_log: &HookLog,
) -> anyhow::Result<()> {
    // The shell built here is the one waited on below, so it always runs at
    // normal priority (see [`detached_shell_spawn`]); the lowered policy is
    // applied inside the script, to the backgrounded job only.
    let mut child = detached_shell_spawn(worktree_path, command, context_json, log_file, hook_log)?
        .spawn()
        .context("Failed to spawn detached process")?;

    // Wait for sh to exit (immediate, doesn't block on background command)
    child
        .wait()
        .context("Failed to wait for detachment shell")?;

    Ok(())
}

#[cfg(windows)]
fn spawn_detached_windows(
    worktree_path: &Path,
    command: &str,
    log_file: fs::File,
    context_json: Option<&str>,
) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    use worktrunk::shell_exec::ShellConfig;

    // CREATE_NEW_PROCESS_GROUP: Creates new process group (0x00000200)
    // DETACHED_PROCESS: Creates process without console (0x00000008)
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
    const DETACHED_PROCESS: u32 = 0x00000008;

    let shell = ShellConfig::get()?;

    // Build the command based on shell type
    let mut cmd = if shell.is_posix() {
        // Git Bash available - use same syntax as Unix
        let full_command = match context_json {
            Some(json) => {
                // Use printf to pipe JSON to the command's stdin (same as Unix)
                format!(
                    "printf '%s' {} | {{ {}{} }}",
                    shell_escape::escape(json.into()),
                    command,
                    posix_command_separator(command)
                )
            }
            None => command.to_string(),
        };
        shell.command(&full_command)
    } else {
        // PowerShell fallback
        let full_command = match context_json {
            Some(json) => {
                // PowerShell single-quote escaping:
                // - Single quotes prevent variable expansion ($) and are literal
                // - Backticks are literal in single quotes (NOT escape characters)
                // - Only single quotes need doubling (`'` → `''`)
                // See: https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.core/about/about_quoting_rules
                let escaped_json = json.replace('\'', "''");
                // Pipe JSON to the command via PowerShell script block
                format!("'{}' | & {{ {} }}", escaped_json, command)
            }
            None => command.to_string(),
        };
        shell.command(&full_command)
    };

    cmd.current_dir(worktree_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(
            log_file
                .try_clone()
                .context("Failed to clone log file handle")?,
        ))
        .stderr(Stdio::from(log_file))
        .creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    // Prevent hooks from writing to the directive file
    worktrunk::shell_exec::scrub_directive_env_vars(&mut cmd);
    cmd.spawn().context("Failed to spawn detached process")?;

    // Windows: Process is fully detached via DETACHED_PROCESS flag,
    // no need to wait (unlike Unix which waits for the outer shell)

    Ok(())
}

/// Spawn a detached background process by executing a binary directly.
///
/// Unlike [`spawn_detached`] (which wraps a shell command in `sh -c`), this
/// spawns the executable without an intermediate shell. Stdin bytes are written
/// to the child's stdin pipe and then the pipe is closed.
///
/// Used for structured child processes like `wt hook run-pipeline` where the parent
/// passes data via stdin rather than through a temp file or shell arguments.
pub fn spawn_detached_exec(
    repo: &Repository,
    worktree_path: &Path,
    program: &Path,
    args: &[&str],
    branch: &str,
    hook_log: &HookLog,
    stdin_bytes: &[u8],
) -> anyhow::Result<std::path::PathBuf> {
    let (log_path, log_file) = create_detach_log(repo, branch, hook_log)?;

    log::debug!(
        "$ {} {} (detached, logging to {})",
        program.display(),
        args.join(" "),
        log_path.file_name().unwrap_or_default().to_string_lossy()
    );

    #[cfg(unix)]
    {
        spawn_detached_exec_unix(
            worktree_path,
            program,
            args,
            log_file,
            stdin_bytes,
            hook_log,
        )?;
    }

    #[cfg(windows)]
    {
        spawn_detached_exec_windows(worktree_path, program, args, log_file, stdin_bytes)?;
    }

    Ok(log_path)
}

#[cfg(unix)]
fn spawn_detached_exec_unix(
    worktree_path: &Path,
    program: &Path,
    args: &[&str],
    log_file: fs::File,
    stdin_bytes: &[u8],
    hook_log: &HookLog,
) -> anyhow::Result<()> {
    use std::io::Write;

    // Build (priority policy + detachment) in [`detached_exec_spawn`], then run it.
    let mut child = detached_exec_spawn(worktree_path, program, args, log_file, hook_log)?
        .spawn()
        .context("Failed to spawn detached process")?;

    if let Some(mut stdin) = child.stdin.take() {
        // Ignore BrokenPipe — child may exit before reading all input.
        let _ = stdin.write_all(stdin_bytes);
    }

    Ok(())
}

#[cfg(windows)]
fn spawn_detached_exec_windows(
    worktree_path: &Path,
    program: &Path,
    args: &[&str],
    log_file: fs::File,
    stdin_bytes: &[u8],
) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::windows::process::CommandExt;

    const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
    const DETACHED_PROCESS: u32 = 0x00000008;

    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(worktree_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(
            log_file
                .try_clone()
                .context("Failed to clone log file handle")?,
        ))
        .stderr(Stdio::from(log_file))
        .creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    worktrunk::shell_exec::scrub_directive_env_vars(&mut cmd);
    let mut child = cmd.spawn().context("Failed to spawn detached process")?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_bytes);
    }

    Ok(())
}

/// How old a `.git/wt/trash/` entry must be before [`sweep_stale_trash`] deletes it.
pub const TRASH_STALE_THRESHOLD_SECS: u64 = 24 * 60 * 60;

/// Fire-and-forget cleanup of stale entries in `.git/wt/trash/`.
///
/// Worktree removal uses a fast path that renames the worktree into
/// `.git/wt/trash/<name>-<timestamp>/` and deletes it in a detached background
/// process. If that process is interrupted (SIGKILL, reboot, disk full), the
/// renamed directory is orphaned. `wt remove` calls this function after its
/// primary user-visible output — so the sweep never delays the progress or
/// success message — to provide eventual cleanup: entries older than
/// [`TRASH_STALE_THRESHOLD_SECS`] are removed by a single detached `rm -rf`.
///
/// Best effort: directory read failures and spawn failures are logged at debug
/// level and otherwise ignored. The sweep is purely additive — the primary
/// `wt remove` operation proceeds regardless of outcome.
pub fn sweep_stale_trash(repo: &Repository) {
    let trash_dir = repo.wt_trash_dir();
    let stale = collect_stale_trash_entries(&trash_dir, epoch_now(), TRASH_STALE_THRESHOLD_SECS);
    if stale.is_empty() {
        return;
    }

    // Join all paths into a single `rm -rf` invocation so we spawn one
    // background process regardless of how many entries are stale.
    let escaped: Vec<String> = stale
        .iter()
        .map(|p| shell_escape::escape(p.to_string_lossy().as_ref().into()).into_owned())
        .collect();
    let command = format!("rm -rf -- {}", escaped.join(" "));

    // TODO: the sweep is global (not branch-scoped), but `HookLog::path()`
    // always prefixes with a branch segment, so we pass a fake `"wt"` here.
    // Cleaner would be a top-level variant resolving to `internal/{op}.log`
    // alongside the other shared logs (`commands.jsonl`, `trace.log`, etc.).
    if let Err(e) = spawn_detached(
        repo,
        &repo.wt_dir(),
        &command,
        "wt",
        &HookLog::internal(InternalOp::TrashSweep),
        None,
    ) {
        log::debug!("Failed to spawn stale trash sweep: {e}");
    }
}

/// Collect paths in `trash_dir` whose embedded timestamp is older than
/// `threshold_secs` relative to `now`.
///
/// Entries whose filename can't be parsed as `<name>-<timestamp>` are skipped —
/// the sweep only touches directories worktrunk created via
/// [`worktrunk::git::remove::stage_worktree_removal`].
fn collect_stale_trash_entries(trash_dir: &Path, now: u64, threshold_secs: u64) -> Vec<PathBuf> {
    let Ok(read_dir) = fs::read_dir(trash_dir) else {
        return Vec::new();
    };

    read_dir
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name();
            let timestamp = parse_trash_entry_timestamp(name.to_str()?)?;
            let age = now.saturating_sub(timestamp);
            (age >= threshold_secs).then(|| entry.path())
        })
        .collect()
}

/// Extract the Unix timestamp suffix from a trash entry filename.
///
/// Filenames produced by [`worktrunk::git::remove::stage_worktree_removal`]
/// have the form `<name>-<timestamp>`, where timestamp is a bare unsigned
/// integer in Unix epoch seconds. The worktree name may contain hyphens, so
/// splitting from the right and parsing the tail is unambiguous.
fn parse_trash_entry_timestamp(name: &str) -> Option<u64> {
    let (_, suffix) = name.rsplit_once('-')?;
    suffix.parse::<u64>().ok()
}

/// Build shell command for background removal of a staged (renamed) worktree.
///
/// This is used after the worktree has been renamed to a staging path,
/// git metadata has been pruned, and the branch has been deleted synchronously.
///
/// When `changed_directory` is true — the shell is cd-ing away from the removed
/// worktree — a placeholder directory is created at `original_path` so the shell's
/// working directory remains valid until the wrapper has processed the `cd`
/// directive. Without this, shells that validate `$env.PWD` (notably Nushell)
/// emit errors between binary exit and the `cd`. The background command then
/// waits for the shell wrapper before cleaning up the placeholder.
///
/// When `changed_directory` is false, no placeholder exists, so the background
/// command just removes the staged directory directly.
///
/// # Design alternatives evaluated (2026-04)
///
/// Two weaknesses in the current design prompted an investigation:
///
/// 1. **Silent `rmdir` failure.** If anything lands in the placeholder
///    during the 1-second sleep (e.g., macOS `.DS_Store`, a filesystem
///    race, an editor saving against the old path), `rmdir` fails silently
///    because of `2>/dev/null`, and the empty directory at `original_path`
///    lingers forever. This was the root cause of an intermittent
///    `test_bare_repo_merge_workflow` flake.
/// 2. **"Create then delete" placeholder lifecycle.** wt creates an empty
///    directory that the background shell removes one second later; its
///    only purpose is keeping `$PWD` valid for shells (notably Nushell)
///    that stat it between wt's exit and the wrapper's `cd`.
///
/// Two alternatives were prototyped and reviewed; neither was adopted.
///
/// ## Option A — Fully deferred cleanup with a pending-removal marker
///
/// Sync phase shrinks to: write a `PendingRemoval` marker under
/// `<git-common-dir>/wt/pending/`, spawn detached `wt internal
/// finish-removal <marker>`, exit. The detached process sleeps 1 second,
/// then does rename + prune + `branch -D` + `rm -rf` + marker delete —
/// the work that today happens synchronously. Concurrent operations
/// (e.g., `wt switch --create <same-branch>` within the 1-second window)
/// check for matching markers and force-finish the cleanup inline via a
/// `finish_blocking_for` helper. Crashed cleanup processes are reclaimed
/// by extending the existing `sweep_stale_trash` path with a
/// `sweep_stale_pending` variant.
///
/// Benefits: eliminates the placeholder lifecycle entirely (the original
/// path never disappears during wt's execution, so `$PWD` stays valid
/// "for free"); no `rmdir` silent-failure mode; marker-based
/// coordination on the recreate race.
///
/// Drawbacks surfaced by Codex review:
///
/// - **Data safety (P1).** The clean-check runs sync but the rename
///   runs ~1 second later. Writes to existing files during that window
///   (editor save, background build) are silently renamed into trash
///   and `rm -rf`'d. Today's sync rename keeps that window
///   microsecond-wide. Mitigation: revalidate cleanliness in the
///   finisher and bail on dirty — but that turns "remove" into a silent
///   no-op visible only in log files.
/// - **Hook timing (P2).** `spawn_hooks_after_remove` runs right after
///   the sync phase returns. In the deferred design, `post-remove`
///   hooks fire while `git worktree list` still reports the worktree
///   and the branch still exists, contrary to the hook's documented
///   contract. Fix: move hook invocation into the finisher.
/// - **Retained-branch coordination (P1).** The marker's `branch` field
///   must be recorded independently of the `delete_branch` flag, or
///   `finish_blocking_for(Some("feature"), ..)` misses markers whose
///   branch was retained (`--no-delete-branch`, unmerged safe-delete).
/// - **Complexity cost.** New module (`src/commands/pending.rs`), new
///   hidden CLI subcommand (`wt internal finish-removal`), sweep
///   recovery, coordination calls in `plan_switch`,
///   `validate_worktree_creation`, and `handle_remove_command`. ~450
///   lines of new code plus tests.
///
/// ## Option B — Sync rename + `rm -rf` instead of `rmdir`
///
/// Keep the current sync phase (rename + prune + `branch -D` + create
/// placeholder), add the pending-removal marker + coordination hooks,
/// and in this function substitute `rm -rf <placeholder>` for
/// `rmdir <placeholder> 2>/dev/null`.
///
/// Benefits: fixes the flake's root cause (silent-failure mode gone);
/// inherits marker-based coordination; keeps the data-safety window at
/// microseconds; keeps hook timing correct.
///
/// Drawbacks:
///
/// - Doesn't eliminate the "create then delete" placeholder pattern —
///   just makes its cleanup robust.
/// - Introduces a narrow new window: if something writes to the
///   placeholder during the 1-second sleep, `rm -rf` deletes it.
///   Today's silent `rmdir` accidentally preserves such writes as
///   orphaned leftovers (ugly but data-preserving). Mitigation:
///   revalidate emptiness in the finisher and skip `rm -rf` on
///   non-empty placeholders — turns that accidental preservation into a
///   deliberate invariant.
///
/// ## Decision
///
/// Neither was adopted. The flaky test was fixed at the test layer by
/// teaching `wait_for_worktree_removed` to accept "gone or empty
/// placeholder" as the success condition — matching what
/// `assert_worktree_removed` already documents. If flakiness resurfaces
/// or the visible-placeholder aesthetic becomes a real friction point,
/// Option B is the low-risk path forward: strictly dominates main
/// except for the narrow write-into-placeholder edge case, and reuses
/// most of the pending-module work from Option A.
pub fn build_remove_command_staged(
    staged_path: &std::path::Path,
    original_path: &std::path::Path,
    changed_directory: bool,
) -> String {
    use shell_escape::escape;

    let staged_path_str = staged_path.to_string_lossy();
    let staged_escaped = escape(staged_path_str.as_ref().into());

    if changed_directory {
        let original_path_str = original_path.to_string_lossy();
        let original_escaped = escape(original_path_str.as_ref().into());

        // sleep 1: give the shell wrapper time to cd away before removing the placeholder.
        // rmdir: remove the empty placeholder (safe — only removes empty directories).
        // rm -rf: remove the staged worktree contents.
        // Use -- to prevent option parsing for paths starting with -
        format!(
            "sleep 1 && rmdir -- {} 2>/dev/null; rm -rf -- {}",
            original_escaped, staged_escaped
        )
    } else {
        // No placeholder to clean up — just remove the staged directory.
        format!("rm -rf -- {}", staged_escaped)
    }
}

/// Build shell command for background worktree removal (legacy path).
///
/// This is the fallback for when rename-based removal fails (e.g., cross-filesystem)
/// or for foreground mode where `git worktree remove` provides better error messages.
///
/// `branch_to_delete` is the branch to delete after removing the worktree.
/// Pass `None` for detached HEAD or when branch should be retained.
/// This decision is computed upfront (checking if branch is merged) before spawning the background process.
///
/// `force_worktree` adds `--force` to `git worktree remove`, allowing removal
/// even when the worktree contains untracked files (like build artifacts).
///
/// When `changed_directory` is true, a 1-second delay runs first so the shell
/// wrapper can cd away before the directory is removed. When false (removing a
/// non-current worktree), the removal runs immediately.
pub fn build_remove_command(
    worktree_path: &std::path::Path,
    branch_to_delete: Option<&str>,
    force_worktree: bool,
    changed_directory: bool,
) -> String {
    use shell_escape::escape;

    let worktree_path_str = worktree_path.to_string_lossy();
    let worktree_escaped = escape(worktree_path_str.as_ref().into());

    // Stop fsmonitor daemon first (best effort - ignore errors)
    // This prevents zombie daemons from accumulating when using builtin fsmonitor
    let stop_fsmonitor = format!(
        "{{ git -C {} fsmonitor--daemon stop 2>/dev/null || true; }}",
        worktree_escaped
    );

    let force_flag = if force_worktree { " --force" } else { "" };

    // When removing the current worktree, delay so the shell wrapper can cd away
    // before the directory is removed. The primary fix for the "shell-init: error
    // retrieving current directory" race is in the fish wrapper (using builtins
    // instead of subprocesses to read the directive), but this provides defense in
    // depth for other shells and edge cases.
    let prefix = if changed_directory {
        format!("sleep 1 && {} && ", stop_fsmonitor)
    } else {
        format!("{} && ", stop_fsmonitor)
    };

    match branch_to_delete {
        Some(branch_name) => {
            let branch_escaped = escape(branch_name.into());
            format!(
                "{}git worktree remove{} {} && git branch -D {}",
                prefix, force_flag, worktree_escaped, branch_escaped
            )
        }
        None => {
            format!(
                "{}git worktree remove{} {}",
                prefix, force_flag, worktree_escaped
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use insta::assert_snapshot;
    use path_slash::PathExt as _;

    use super::*;

    #[test]
    fn test_sanitize_for_filename() {
        // Path separators, Windows-illegal characters, multiple special chars,
        // already-safe names, and reserved prefix names
        assert_snapshot!(
            [
                ("path separator /", sanitize_for_filename("feature/branch")),
                (r"path separator \", sanitize_for_filename(r"feature\branch")),
                ("colon", sanitize_for_filename("bug:123")),
                ("angle brackets", sanitize_for_filename("fix<angle>")),
                ("pipe", sanitize_for_filename("fix|pipe")),
                ("question mark", sanitize_for_filename("fix?question")),
                ("wildcard", sanitize_for_filename("fix*wildcard")),
                ("quotes", sanitize_for_filename(r#"fix"quotes""#)),
                ("multiple special", sanitize_for_filename(r#"a/b\c<d>e:f"g|h?i*j"#)),
                ("already safe", sanitize_for_filename("normal-branch")),
                ("underscore", sanitize_for_filename("branch_with_underscore")),
                ("reserved prefix CONSOLE", sanitize_for_filename("CONSOLE")),
                ("reserved prefix COM10", sanitize_for_filename("COM10")),
            ]
            .into_iter()
            .map(|(label, val)| format!("{label}: {val}"))
            .collect::<Vec<_>>()
            .join("\n"),
            @r"
        path separator /: feature-branch-30k
        path separator \: feature-branch-k37
        colon: bug-123-4xh
        angle brackets: fix-angle-q9m
        pipe: fix-pipe-68k
        question mark: fix-question-ab6
        wildcard: fix-wildcard-38y
        quotes: fix-quotes-2xu
        multiple special: a-b-c-d-e-f-g-h-i-j-obi
        already safe: normal-branch
        underscore: branch_with_underscore
        reserved prefix CONSOLE: CONSOLE
        reserved prefix COM10: COM10
        "
        );

        // Windows reserved device names are handled (produce valid filenames)
        // The sanitize-filename crate replaces these rather than prefixing
        // Note: crate matches COM0-9/LPT0-9, stricter than Windows (which only reserves 1-9)
        for name in [
            "CON", "con", "PRN", "AUX", "NUL", "COM0", "COM1", "com9", "LPT0", "LPT1", "lpt9",
        ] {
            let result = sanitize_for_filename(name);
            assert!(!result.is_empty() && result.len() > 3, "{name} -> {result}");
        }

        // Collision avoidance: different inputs produce different outputs
        let a = sanitize_for_filename("feature/x");
        let b = sanitize_for_filename("feature-x");
        assert_ne!(a, b, "should not collide: {a} vs {b}");
    }

    // ==================== build_detached_shell_command (unix) ====================
    //
    // brw-6ykybd: the shell wt waits on must run at normal priority; only the
    // backgrounded command inside it may carry the low-priority prefix.

    #[cfg(unix)]
    #[test]
    fn detached_shell_waits_on_plain_sh_not_priority_wrapper() {
        // Regression pin: the Command spawn_detached_unix waits on must be
        // plain `sh` even for lowered internal ops. Reverting to
        // worktrunk::priority::command("sh", true) would make the program
        // /usr/sbin/taskpolicy (macOS) or nice/ionice (Linux), and these
        // assertions fail. Uses the real builder with a user hook, whose
        // priority is never lowered, and expects the exact legacy script.
        let worktree = tempfile::tempdir().unwrap();
        let log_file = tempfile::NamedTempFile::new().unwrap();
        let user_hook = HookLog::hook(HookSource::User, HookType::PostStart, "server");
        let plain = detached_shell_spawn(
            worktree.path(),
            "echo hi",
            None,
            log_file.as_file().try_clone().unwrap(),
            &user_hook,
        )
        .unwrap();
        assert_eq!(plain.get_program(), "sh");
        let args: Vec<&str> = plain.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(args, ["-c", "{ echo hi; } &"]);
    }

    #[cfg(unix)]
    #[test]
    fn detached_shell_no_prefix_no_context_is_legacy_form() {
        assert_eq!(
            build_detached_shell_command("echo hi", None, &[]),
            "{ echo hi; } &"
        );
    }

    #[cfg(unix)]
    #[test]
    fn detached_shell_no_prefix_with_context_is_legacy_form() {
        // Byte-for-byte the historical printf-pipe form (user hooks path).
        assert_eq!(
            build_detached_shell_command("echo hi", Some(r#"{"a":1}"#), &[]),
            r#"{ printf '%s' '{"a":1}' | { echo hi; }; } &"#
        );
    }

    #[cfg(unix)]
    #[test]
    fn detached_shell_macos_prefix_wraps_only_inner_command() {
        assert_eq!(
            build_detached_shell_command("echo hi", None, &["/usr/sbin/taskpolicy", "-b"]),
            "{ /usr/sbin/taskpolicy -b sh -c 'echo hi'; } &"
        );
    }

    #[cfg(unix)]
    #[test]
    fn detached_shell_linux_prefix_wraps_only_inner_command() {
        assert_eq!(
            build_detached_shell_command("rm -rf x", None, &["nice", "-n", "19", "--"]),
            "{ nice -n 19 -- sh -c 'rm -rf x'; } &"
        );
    }

    #[cfg(unix)]
    #[test]
    fn detached_shell_prefix_with_context_keeps_printf_inside_inner() {
        // JSON with quotes, single quotes, $ and a newline must survive two
        // levels of single-quoting; structural check here, delivery is proven
        // by the execution test below.
        let json = "line1\n{\"k\": \"it's $HOME `x` $(y)\"}";
        let script =
            build_detached_shell_command("cat", Some(json), &["/usr/sbin/taskpolicy", "-b"]);
        assert!(
            script.starts_with("{ /usr/sbin/taskpolicy -b sh -c '"),
            "outer wrapper missing: {script}"
        );
        assert!(script.ends_with("'; } &"), "inner not closed: {script}");
        // The printf pipe belongs to the inner script, not the outer wrapper
        // (escaping rewrites the literal `printf '%s'` inside the quotes).
        assert_eq!(script.matches("printf").count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn detached_shell_low_prefix_delivers_json_to_backgrounded_command() {
        // Execution check: run the built script under sh with a plain `env`
        // prefix and confirm the backgrounded command receives the context
        // JSON on stdin, intact through the nested quoting.
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("out.json");
        let json = "line1\n{\"k\": \"it's $HOME `x` $(y)\"}";
        let escaped_out = shell_escape::escape(out_path.to_string_lossy());
        let command = format!("cat > {escaped_out}");
        let script = build_detached_shell_command(&command, Some(json), &["env"]);

        let status = Command::new("sh")
            .arg("-c")
            .arg(&script)
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "outer shell failed: {script}");

        // The backgrounded job runs after the outer shell exits; poll briefly.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Ok(contents) = fs::read_to_string(&out_path) {
                if contents == json {
                    return;
                }
                assert!(
                    json.starts_with(&contents),
                    "backgrounded command received corrupted stdin: {contents:?}"
                );
                // Partial write; keep polling until the full payload lands.
            }
            assert!(
                std::time::Instant::now() < deadline,
                "backgrounded command never ran or never wrote its stdin"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn test_posix_command_separator() {
        // Commands ending with newline don't need separator
        assert_eq!(posix_command_separator("echo hello\n"), "");

        // Commands ending with semicolon don't need separator
        assert_eq!(posix_command_separator("echo hello;"), "");

        // Commands without trailing newline/semicolon need separator
        assert_eq!(posix_command_separator("echo hello"), ";");

        // Empty command needs separator
        assert_eq!(posix_command_separator(""), ";");

        // Commands with internal newlines but not trailing
        assert_eq!(posix_command_separator("echo\nhello"), ";");

        // Commands with internal semicolons but not trailing
        assert_eq!(posix_command_separator("echo; hello"), ";");
    }

    #[test]
    fn test_build_remove_command() {
        use std::path::PathBuf;

        let path = PathBuf::from("/tmp/test-worktree");

        // changed_directory=true: sleep before removal
        assert_snapshot!(build_remove_command(&path, None, false, true), @"sleep 1 && { git -C /tmp/test-worktree fsmonitor--daemon stop 2>/dev/null || true; } && git worktree remove /tmp/test-worktree");
        assert_snapshot!(build_remove_command(&path, Some("feature-branch"), false, true), @"sleep 1 && { git -C /tmp/test-worktree fsmonitor--daemon stop 2>/dev/null || true; } && git worktree remove /tmp/test-worktree && git branch -D feature-branch");

        // changed_directory=false: no sleep
        assert_snapshot!(build_remove_command(&path, None, false, false), @"{ git -C /tmp/test-worktree fsmonitor--daemon stop 2>/dev/null || true; } && git worktree remove /tmp/test-worktree");
        assert_snapshot!(build_remove_command(&path, Some("feature-branch"), false, false), @"{ git -C /tmp/test-worktree fsmonitor--daemon stop 2>/dev/null || true; } && git worktree remove /tmp/test-worktree && git branch -D feature-branch");

        // With force flag
        assert_snapshot!(build_remove_command(&path, None, true, true), @"sleep 1 && { git -C /tmp/test-worktree fsmonitor--daemon stop 2>/dev/null || true; } && git worktree remove --force /tmp/test-worktree");

        // Shell escaping for special characters
        let special_path = PathBuf::from("/tmp/test worktree");
        assert_snapshot!(build_remove_command(&special_path, Some("feature/branch"), false, true), @"sleep 1 && { git -C '/tmp/test worktree' fsmonitor--daemon stop 2>/dev/null || true; } && git worktree remove '/tmp/test worktree' && git branch -D feature/branch");
    }

    #[test]
    fn test_build_remove_command_staged() {
        let staged_path = PathBuf::from("/tmp/repo/.git/wt/trash/my-project.feature-1234567890");
        let original_path = PathBuf::from("/tmp/my-project.feature");

        // changed_directory=true: placeholder cleanup before rm -rf
        assert_snapshot!(build_remove_command_staged(&staged_path, &original_path, true), @"sleep 1 && rmdir -- /tmp/my-project.feature 2>/dev/null; rm -rf -- /tmp/repo/.git/wt/trash/my-project.feature-1234567890");

        // changed_directory=false: just rm -rf, no placeholder
        assert_snapshot!(build_remove_command_staged(&staged_path, &original_path, false), @"rm -rf -- /tmp/repo/.git/wt/trash/my-project.feature-1234567890");

        // Shell escaping for special characters (space in path)
        let special_path = PathBuf::from("/tmp/repo/.git/wt/trash/test worktree-123");
        let special_original = PathBuf::from("/tmp/test worktree");
        assert_snapshot!(build_remove_command_staged(&special_path, &special_original, true), @"sleep 1 && rmdir -- '/tmp/test worktree' 2>/dev/null; rm -rf -- '/tmp/repo/.git/wt/trash/test worktree-123'");
    }

    #[test]
    fn test_hook_log_path() {
        use worktrunk::git::HookType;

        let log_dir = Path::new("/repo/.git/wt/logs");

        // Hook path: {log_dir}/{sanitized-branch}/{source}/{hook-type}/{sanitized-name}.log
        let log = HookLog::hook(HookSource::User, HookType::PostStart, "server");
        assert_snapshot!(
            log.path(log_dir, "main").to_slash_lossy(),
            @"/repo/.git/wt/logs/main/user/post-start/server.log"
        );

        // Slash in branch name gets sanitized (feature/auth → feature-auth-{hash})
        assert_snapshot!(
            log.path(log_dir, "feature/auth").to_slash_lossy(),
            @"/repo/.git/wt/logs/feature-auth-j34/user/post-start/server.log"
        );

        // Project source
        let log = HookLog::hook(HookSource::Project, HookType::PreStart, "build");
        assert_snapshot!(
            log.path(log_dir, "main").to_slash_lossy(),
            @"/repo/.git/wt/logs/main/project/pre-start/build.log"
        );

        // Internal operation path: {log_dir}/{sanitized-branch}/internal/{op}.log
        assert_snapshot!(
            HookLog::internal(InternalOp::Remove).path(log_dir, "main").to_slash_lossy(),
            @"/repo/.git/wt/logs/main/internal/remove.log"
        );

        // Non-branch-scoped internal ops (like TrashSweep) use a pseudo-branch
        // at the top level — `wt remove` calls this with branch = "wt".
        assert_snapshot!(
            HookLog::internal(InternalOp::TrashSweep).path(log_dir, "wt").to_slash_lossy(),
            @"/repo/.git/wt/logs/wt/internal/trash-sweep.log"
        );
    }

    /// The test harness must actually set the priority knob this module reads.
    ///
    /// [`internal_op_low_priority`] reads the environment directly, so a rename
    /// or typo on either side — the `STATIC_TEST_ENV_VARS` key or
    /// `NORMAL_PRIORITY_ENV` — would break the knob end to end while every test
    /// still passed on an idle host (the background-removal integration tests
    /// only fail under load). Assert the harness's static env table carries
    /// this constant's name with the exact value the knob matches.
    #[cfg(unix)]
    #[test]
    fn test_normal_priority_knob_matches_test_harness_env() {
        let entry = worktrunk::testing::STATIC_TEST_ENV_VARS
            .iter()
            .find(|(key, _)| *key == NORMAL_PRIORITY_ENV)
            .unwrap_or_else(|| {
                panic!(
                    "STATIC_TEST_ENV_VARS does not contain {NORMAL_PRIORITY_ENV:?}; the wt \
                     binaries spawned by tests would run detached internal operations at \
                     lowered priority and background-removal tests could starve on a loaded host"
                )
            });
        assert_eq!(
            entry.1, "1",
            "{NORMAL_PRIORITY_ENV} must be \"1\" for the knob to apply"
        );
    }

    /// Drive the detached-spawn priority policy across knob values: both
    /// [`internal_op_low_priority`] and the [`Command`]s
    /// [`detached_shell_spawn`]/[`detached_exec_spawn`] build for
    /// `spawn_detached`/`spawn_detached_exec`.
    ///
    /// The crate forbids unsafe code, so this process cannot mutate its own
    /// environment (`std::env::set_var` is `unsafe` in edition 2024). Run the
    /// test binary itself as a child process with a controlled environment
    /// instead, so the tested function and the tested `Command`s are the ones on
    /// the live path: a regression in the env read, or a spawn path that stops
    /// using the policy, fails here deterministically, not just as intermittent
    /// background-removal failures on a loaded host.
    #[cfg(unix)]
    #[test]
    fn test_internal_op_low_priority() {
        // (case name, knob value); expectations are hardcoded in the child.
        let cases: &[(&str, Option<&str>)] = &[
            ("unset", None),
            ("one", Some("1")),
            ("zero", Some("0")),
            ("empty", Some("")),
            ("word", Some("true")),
            ("user-hook-knob", Some("1")),
            ("user-hook-unset", None),
            // The Commands the spawn paths run; see the child.
            ("spawn-unset", None),
            ("spawn-one", Some("1")),
            ("spawn-zero", Some("0")),
            ("spawn-user-hook-unset", None),
            ("spawn-user-hook-knob", Some("1")),
            // Actually runs the built Commands, production default.
            ("spawn-runs", None),
        ];
        for (case, knob) in cases {
            let mut cmd = worktrunk::shell_exec::Cmd::new(
                std::env::current_exe()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            )
            // `--exact` matches the full test path; a short name would match
            // nothing and the child would exit 0 having run no tests.
            .arg("--exact")
            .arg("commands::process::tests::internal_op_low_priority_child")
            .arg("--nocapture")
            .env("KNOB_TEST_CASE", *case);
            // Set or remove, never both: `Cmd` applies removals after sets.
            cmd = match knob {
                Some(value) => cmd.env(NORMAL_PRIORITY_ENV, *value),
                None => cmd.env_remove(NORMAL_PRIORITY_ENV),
            };
            let output = cmd.run().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "case {case:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            // Guard against a filter mismatch making the child vacuously pass.
            assert!(
                stdout.contains("1 passed"),
                "case {case:?}: child ran no test (filter mismatch?): {stdout}"
            );
        }
    }

    /// Child process for [`test_internal_op_low_priority`], run with one
    /// controlled `NORMAL_PRIORITY_ENV` value per invocation. Expectations are
    /// hardcoded per case here — not derived from the environment — so the
    /// driver cannot make the check tautological.
    #[cfg(unix)]
    #[test]
    fn internal_op_low_priority_child() {
        let Some(case) = std::env::var("KNOB_TEST_CASE").ok() else {
            // Run directly (full suite): meaningful only under the driver,
            // which sets the case and the controlled knob value.
            return;
        };
        let remove = HookLog::internal(InternalOp::Remove);
        let sweep = HookLog::internal(InternalOp::TrashSweep);
        let user_hook = HookLog::hook(HookSource::User, HookType::PostStart, "server");
        let worktree = tempfile::tempdir().unwrap();
        let log_file = tempfile::NamedTempFile::new().unwrap();

        // The exact `Command`s `spawn_detached_unix` and `spawn_detached_exec_unix`
        // spawn: asserting on these is asserting on the spawn path, not on a
        // helper it might have stopped calling.
        let shell_spawn = |log: &HookLog| {
            detached_shell_spawn(
                worktree.path(),
                "echo hi",
                None,
                log_file.as_file().try_clone().unwrap(),
                log,
            )
            .unwrap()
        };
        let exec_spawn = |log: &HookLog| {
            detached_exec_spawn(
                worktree.path(),
                Path::new("/bin/echo"),
                &["run-pipeline"],
                log_file.as_file().try_clone().unwrap(),
                log,
            )
            .unwrap()
        };

        match case.as_str() {
            // Production default (knob unset): internal ops run at lowered priority.
            "unset" => {
                assert!(internal_op_low_priority(&remove));
                assert!(internal_op_low_priority(&sweep));
            }
            // Test knob: "1" raises internal ops to normal priority.
            "one" => {
                assert!(!internal_op_low_priority(&remove));
                assert!(!internal_op_low_priority(&sweep));
            }
            // Any other value keeps the default — the knob only matches "1".
            "zero" | "empty" | "word" => {
                assert!(internal_op_low_priority(&remove));
                assert!(internal_op_low_priority(&sweep));
            }
            // User hooks are always normal priority; the knob can't lower them.
            "user-hook-knob" | "user-hook-unset" => {
                assert!(!internal_op_low_priority(&user_hook));
            }
            // The Commands the spawn paths run. They take the `HookLog` (not a
            // bool), so a call site cannot hardcode the priority policy, and
            // asserting here covers a spawn path that stopped using them.
            "spawn-unset" | "spawn-zero" => {
                for log in [&remove, &sweep] {
                    assert_shell_lowered(&shell_spawn(log));
                    assert_lowered(&exec_spawn(log), &["/bin/echo", "run-pipeline"]);
                }
            }
            "spawn-one" => {
                for log in [&remove, &sweep] {
                    assert_bare(&shell_spawn(log), &["sh", "-c", "{ echo hi; } &"]);
                    assert_bare(&exec_spawn(log), &["/bin/echo", "run-pipeline"]);
                }
            }
            "spawn-user-hook-unset" | "spawn-user-hook-knob" => {
                assert_bare(&shell_spawn(&user_hook), &["sh", "-c", "{ echo hi; } &"]);
                assert_bare(&exec_spawn(&user_hook), &["/bin/echo", "run-pipeline"]);
            }
            // The built Commands really run: the wrapper binaries exist, the
            // child executes and its output lands in the log file.
            "spawn-runs" => {
                use std::io::Write;
                for log in [&remove, &sweep] {
                    let probe_log = tempfile::NamedTempFile::new().unwrap();

                    let mut child = detached_shell_spawn(
                        worktree.path(),
                        "echo probe-shell",
                        None,
                        probe_log.as_file().try_clone().unwrap(),
                        log,
                    )
                    .unwrap()
                    .spawn()
                    .unwrap();
                    child.wait().unwrap();
                    // The waited-on shell exits once the job is backgrounded, so
                    // the job's output arrives later: poll for it.
                    let mut logged = String::new();
                    for _ in 0..200 {
                        logged = fs::read_to_string(probe_log.path()).unwrap();
                        if logged.contains("probe-shell") {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    assert!(
                        logged.contains("probe-shell"),
                        "shell spawn wrote nothing to the log: {logged:?}"
                    );

                    let mut child = detached_exec_spawn(
                        worktree.path(),
                        Path::new("/bin/echo"),
                        &["probe-exec"],
                        probe_log.as_file().try_clone().unwrap(),
                        log,
                    )
                    .unwrap()
                    .spawn()
                    .unwrap();
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(b"");
                    }
                    child.wait().unwrap();
                    let logged = fs::read_to_string(probe_log.path()).unwrap();
                    assert!(
                        logged.contains("probe-exec"),
                        "exec spawn wrote nothing to the log: {logged:?}"
                    );
                }
            }
            other => panic!("unknown case {other:?}"),
        }
    }

    #[cfg(unix)]
    fn argv(cmd: &Command) -> Vec<String> {
        let mut argv = vec![cmd.get_program().to_str().unwrap().to_string()];
        argv.extend(cmd.get_args().map(|a| a.to_str().unwrap().to_string()));
        argv
    }

    /// The command runs `tail` directly, with no priority wrapper.
    #[cfg(unix)]
    fn assert_bare(cmd: &Command, tail: &[&str]) {
        assert_eq!(argv(cmd), tail, "expected an unwrapped command");
    }

    /// The shell spawn is plain `sh -c <script>` (never the priority wrapper
    /// itself, brw-6ykybd); the platform's low-priority prefix sits inside the
    /// script, on the backgrounded job only. Expectations are hardcoded per
    /// platform, not derived from `worktrunk::priority`.
    #[cfg(unix)]
    fn assert_shell_lowered(cmd: &Command) {
        let argv = argv(cmd);
        assert_eq!(
            &argv[..2],
            ["sh", "-c"],
            "waited-on program must be plain sh"
        );
        assert_eq!(argv.len(), 3, "{argv:?}");
        #[cfg(target_os = "macos")]
        assert_eq!(argv[2], "{ /usr/sbin/taskpolicy -b sh -c 'echo hi'; } &");
        #[cfg(not(target_os = "macos"))]
        assert!(
            argv[2].starts_with("{ ") && argv[2].contains("nice -n 19 -- sh -c 'echo hi'"),
            "{argv:?}"
        );
    }

    /// The command runs `tail` under the platform's low-priority wrapper.
    /// Expectations are hardcoded per platform, not derived from
    /// `worktrunk::priority::command`.
    #[cfg(unix)]
    fn assert_lowered(cmd: &Command, tail: &[&str]) {
        let argv = argv(cmd);
        #[cfg(target_os = "macos")]
        {
            let mut expected = vec!["/usr/sbin/taskpolicy", "-b"];
            expected.extend(tail);
            assert_eq!(argv, expected);
        }
        #[cfg(not(target_os = "macos"))]
        {
            // `ionice` is wrapped only where the runner has it.
            assert!(
                argv[0] == "ionice" || argv[0] == "nice",
                "unexpected wrapper in {argv:?}"
            );
            let mut expected = vec!["nice", "-n", "19", "--"];
            expected.extend(tail);
            assert!(
                argv.ends_with(&expected.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
                "{argv:?} does not end with {expected:?}"
            );
        }
    }

    #[test]
    fn test_parse_trash_entry_timestamp() {
        // Simple name with trailing timestamp
        assert_eq!(
            parse_trash_entry_timestamp("feature-1700000000"),
            Some(1700000000)
        );
        // Worktree name containing hyphens — split from the right
        assert_eq!(
            parse_trash_entry_timestamp("my-project.feature-branch-1700000000"),
            Some(1700000000)
        );
        // Missing separator or non-numeric suffix → None (sweep leaves it alone)
        assert_eq!(parse_trash_entry_timestamp("no-timestamp"), None);
        assert_eq!(parse_trash_entry_timestamp("notimestamp"), None);
        assert_eq!(parse_trash_entry_timestamp(""), None);
    }

    #[test]
    fn test_collect_stale_trash_entries() {
        let trash = tempfile::tempdir().unwrap();
        let now: u64 = 1_700_000_000;
        let day = TRASH_STALE_THRESHOLD_SECS;

        // Stale: 2 days old
        let stale = trash.path().join(format!("feature-old-{}", now - 2 * day));
        fs::create_dir(&stale).unwrap();
        // Fresh: 1 hour old
        let fresh = trash.path().join(format!("feature-new-{}", now - 3600));
        fs::create_dir(&fresh).unwrap();
        // Exactly at threshold: 1 day old (inclusive)
        let boundary = trash.path().join(format!("feature-edge-{}", now - day));
        fs::create_dir(&boundary).unwrap();
        // Unparsable: no timestamp suffix — sweep ignores it
        let foreign = trash.path().join("random-folder");
        fs::create_dir(&foreign).unwrap();

        let mut collected = collect_stale_trash_entries(trash.path(), now, day);
        collected.sort();
        let mut expected = vec![stale, boundary];
        expected.sort();
        assert_eq!(collected, expected);
        assert!(
            fresh.exists(),
            "fresh entries must not appear in stale list"
        );
        assert!(foreign.exists(), "unparsable entries must be left alone");
    }

    #[test]
    fn test_collect_stale_trash_entries_missing_dir() {
        let missing = std::path::PathBuf::from("/nonexistent/wt/trash/path");
        assert!(
            collect_stale_trash_entries(&missing, 1_700_000_000, TRASH_STALE_THRESHOLD_SECS)
                .is_empty()
        );
    }
}
