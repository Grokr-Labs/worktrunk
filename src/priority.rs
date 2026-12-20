//! Lowering process priority for background work.
//!
//! Worktrunk runs a handful of operations — background `wt remove` cleanup,
//! stale-trash sweeps, and `step copy-ignored` — that are latency-insensitive
//! but can compete for CPU and disk bandwidth with the foreground session.
//! This module centralises the policy we apply to those operations and the
//! two forms in which we apply it.
//!
//! ## Policy
//!
//! - **macOS**: `taskpolicy -b` enters `PRIO_DARWIN_BG` — lowers CPU
//!   scheduling *and* throttles disk + network I/O (see `setpriority(2)`).
//!   `nice(1)`/`renice(8)` only touch CPU on Darwin, leaving the dominant
//!   cost of a bulk `rm -rf` or reflink-fallback copy on APFS un-throttled.
//! - **Linux**: `nice -n 19` for CPU plus best-effort `ionice -c 3` (idle
//!   class) for I/O. `ionice` is probed once via `which` — it ships in
//!   `util-linux` on every mainstream distro and is enabled in Alpine's
//!   busybox, so the fallback path is only hit on stripped-down environments
//!   (distroless, minimal busybox, etc.).
//! - **Other Unix / Windows**: no-op.
//!
//! ## Why shell out?
//!
//! `setpriority(2)` (with `PRIO_DARWIN_BG` on Darwin) and `setiopolicy_np(3)`
//! would be more direct, but both are unsafe FFI and the crate has
//! `#![forbid(unsafe_code)]`.
//!
//! ## Forms
//!
//! - [`lower_current_process`] — self-lower by pid. Used when the *current*
//!   worktrunk process (and any threads/children it later spawns) should run
//!   at lower priority. The policy is inherited across `fork`/`exec`.
//! - [`command`] — build a [`Command`] that starts its child under the
//!   policy, by wrapping it in `taskpolicy -b <cmd>` or
//!   `ionice … nice … <cmd>`. Used for detached background spawns where we
//!   want the wrapper tool itself to apply the policy and then exec the real
//!   work. **Never apply it to a shell the caller then `wait()`s on**: on a
//!   saturated machine a background-priority shell can be starved before it
//!   reaches its `&` (brw-6ykybd), stalling the waiter indefinitely.
//! - [`wrapper_argv`] — the same policy as a static argv prefix, for callers
//!   that build their own `sh -c` script and must lower only the
//!   *backgrounded* command inside it, never the wrapper shell they wait on.
//!   Empty when the wrapper program is unavailable (missing or not
//!   executable), so the work degrades to normal priority instead of failing
//!   inside the detached script where only the log file would say so.

use std::ffi::OsStr;
#[cfg(target_os = "macos")]
use std::path::Path;
use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;
#[cfg(all(unix, not(target_os = "macos")))]
use std::sync::LazyLock;

/// Whether `ionice` is available on PATH. Probed once per process so we don't
/// stat `$PATH` on every call.
#[cfg(all(unix, not(target_os = "macos")))]
static HAS_IONICE: LazyLock<bool> = LazyLock::new(|| which::which("ionice").is_ok());

/// Whether `nice` is available on PATH. Probed once per process, same
/// rationale as [`HAS_IONICE`]; when it is missing there is no Linux lowering
/// at all and [`wrapper_argv`] degrades to an empty prefix.
#[cfg(all(unix, not(target_os = "macos")))]
static HAS_NICE: LazyLock<bool> = LazyLock::new(|| which::which("nice").is_ok());

/// Lower the current process's scheduling and I/O priority.
///
/// Non-fatal: if a helper binary is missing or fails, we proceed at normal
/// priority. No-op on non-Unix. See the [module docs](self) for the policy
/// applied on each platform.
pub fn lower_current_process() {
    #[cfg(unix)]
    {
        let pid = std::process::id().to_string();
        let quiet = |mut cmd: Command| {
            let _ = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        };

        #[cfg(target_os = "macos")]
        {
            let mut cmd = Command::new("/usr/sbin/taskpolicy");
            cmd.args(["-b", "-p", &pid]);
            quiet(cmd);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut renice = Command::new("renice");
            renice.args(["-n", "19", "-p", &pid]);
            quiet(renice);
            if *HAS_IONICE {
                let mut ionice = Command::new("ionice");
                ionice.args(["-c", "3", "-p", &pid]);
                quiet(ionice);
            }
        }
    }
}

/// Build a [`Command`] that runs `program` at lowered priority when `lower`
/// is set, or at normal priority when not.
///
/// The wrapper tool (`taskpolicy` on macOS, `ionice`/`nice` on Linux) applies
/// the policy and then execs `program`, so policy is inherited by the child
/// and its descendants. `taskpolicy` takes `program` as a positional arg (no
/// `--` separator accepted); safe because callers pass `sh` or an absolute
/// path. See the [module docs](self) for the full policy.
///
/// Never wrap a shell the caller then `wait()`s on — build the script with
/// [`wrapper_argv`] as a prefix on the *backgrounded* command instead, so the
/// waited-on shell runs at normal priority (brw-6ykybd).
pub fn command(program: impl AsRef<OsStr>, lower: bool) -> Command {
    let argv = wrapper_argv(lower);
    if argv.is_empty() {
        return Command::new(program);
    }
    let mut cmd = Command::new(argv[0]);
    cmd.args(&argv[1..]).arg(program);
    cmd
}

/// The low-priority wrapper argv, for callers that build their own shell
/// script and must lower only the backgrounded command inside it.
///
/// Empty when `lower` is unset, on non-Unix, or when the wrapper program is
/// unavailable (macOS checks `taskpolicy` is executable; Linux probes
/// `nice`/`ionice` via `which`) — an empty prefix degrades the work to normal
/// priority rather than failing inside the detached script. Otherwise
/// `["/usr/sbin/taskpolicy", "-b"]` on macOS; on Linux,
/// [`linux_low_priority_argv`] with the one-time `ionice` probe. Joining the
/// elements with spaces and prefixing the (single-quoted) backgrounded command
/// applies the policy to that command only — the wrapper shell that runs the
/// script keeps normal priority. See [`command`] for why a waited-on shell
/// must never carry the policy.
pub fn wrapper_argv(lower: bool) -> &'static [&'static str] {
    if !lower {
        return &[];
    }
    #[cfg(target_os = "macos")]
    {
        if wrapper_executable(Path::new("/usr/sbin/taskpolicy")) {
            &["/usr/sbin/taskpolicy", "-b"]
        } else {
            &[]
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if !*HAS_NICE {
            &[]
        } else {
            linux_low_priority_argv(*HAS_IONICE)
        }
    }
    #[cfg(not(unix))]
    {
        &[]
    }
}

/// Whether the wrapper program at `path` is an executable regular file.
///
/// The detached-spawn script execs the wrapper for the backgrounded job, so a
/// missing or non-executable wrapper would silently skip the background work
/// with only the log file to show it; callers degrade to normal priority
/// instead (brw-6ykybd). macOS-only: the Linux side probes `nice`/`ionice`
/// through `which` (the `HAS_NICE`/`HAS_IONICE` statics), which already
/// establishes executability.
#[cfg(target_os = "macos")]
fn wrapper_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Linux wrapper argv (without the program): `ionice -c 3 -- nice -n 19 --`
/// if `has_ionice`, else `nice -n 19 --`. Extracted so both branches are
/// testable without depending on whether the runner has `ionice` installed.
#[cfg(all(unix, not(target_os = "macos")))]
fn linux_low_priority_argv(has_ionice: bool) -> &'static [&'static str] {
    if has_ionice {
        &["ionice", "-c", "3", "--", "nice", "-n", "19", "--"]
    } else {
        &["nice", "-n", "19", "--"]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args_of(cmd: &Command) -> Vec<&str> {
        cmd.get_args().map(|a| a.to_str().unwrap()).collect()
    }

    #[test]
    fn command_no_lower_returns_bare() {
        let cmd = command("echo", false);
        assert_eq!(cmd.get_program(), "echo");
        assert!(args_of(&cmd).is_empty());
    }

    #[test]
    fn wrapper_argv_no_lower_is_empty() {
        assert!(wrapper_argv(false).is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wrapper_argv_lower_is_taskpolicy_when_available() {
        if wrapper_executable(Path::new("/usr/sbin/taskpolicy")) {
            assert_eq!(wrapper_argv(true), ["/usr/sbin/taskpolicy", "-b"]);
        } else {
            assert!(
                wrapper_argv(true).is_empty(),
                "a missing taskpolicy must degrade to normal priority"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wrapper_executable_missing_path_is_unavailable() {
        // brw-6ykybd: a missing wrapper must be detectable before we choose
        // the prefix, so the background work degrades to normal priority
        // instead of never running.
        assert!(!wrapper_executable(Path::new(
            "/nonexistent/priority-wrapper-test"
        )));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wrapper_executable_requires_executable_regular_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();

        let no_exec = dir.path().join("wrapper-noexec");
        std::fs::write(&no_exec, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&no_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!wrapper_executable(&no_exec));

        let executable = dir.path().join("wrapper-exec");
        std::fs::write(&executable, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(wrapper_executable(&executable));

        // Directories are not executable wrappers.
        assert!(!wrapper_executable(dir.path()));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn linux_low_priority_argv_with_ionice() {
        assert_eq!(
            linux_low_priority_argv(true),
            ["ionice", "-c", "3", "--", "nice", "-n", "19", "--"]
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn linux_low_priority_argv_without_ionice() {
        assert_eq!(linux_low_priority_argv(false), ["nice", "-n", "19", "--"]);
    }

    #[cfg(not(unix))]
    #[test]
    fn wrapper_argv_noop_on_non_unix() {
        assert!(wrapper_argv(true).is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn command_lower_wraps_in_taskpolicy_when_available() {
        if wrapper_executable(Path::new("/usr/sbin/taskpolicy")) {
            let cmd = command("echo", true);
            assert_eq!(cmd.get_program(), "/usr/sbin/taskpolicy");
            assert_eq!(args_of(&cmd), ["-b", "echo"]);
        } else {
            let cmd = command("echo", true);
            assert_eq!(cmd.get_program(), "echo");
            assert!(args_of(&cmd).is_empty());
        }
    }

    #[cfg(not(unix))]
    #[test]
    fn command_lower_noop_on_non_unix() {
        let cmd = command("echo", true);
        assert_eq!(cmd.get_program(), "echo");
        assert!(args_of(&cmd).is_empty());
    }

    #[test]
    fn lower_current_process_does_not_panic() {
        // Exercises the shell-out path; failures are silently swallowed so
        // this is effectively a smoke test that the cfg arms compile and run.
        lower_current_process();
    }
}
