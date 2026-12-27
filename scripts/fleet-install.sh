#!/usr/bin/env bash
# Install the fork's wt on every fleet host from one commit of origin main, and
# prove each host reports that commit. Never Homebrew: the binary is built from
# the fork and placed at ~/.cargo/bin/wt.
#
#   scripts/fleet-install.sh            install <HEAD of this checkout> on every host
#   scripts/fleet-install.sh --check [<sha>]
#                                       read `wt --version` on every host, change nothing;
#                                       <sha> defaults to the tip of origin main
#
# The deploy step of the tracker runs the first form on grunkle, in a checkout of
# the merged commit, and reads the outcome file target/deploy-outcome.
#
# Hosts, in order, grunkle last: grokrlabs, grokr, grunkle (the host that runs the
# deploy step, so the binary the tracker's own checkout uses changes last).
# A host that cannot be reached is reported NOT INSTALLED, the other hosts still
# install, and the result is `failed`, so the next deploy retries it. A host that
# installs but does not read back the commit has its old binary put back.
#
# --check exits 0 only when every host reports <sha> (default: the tip of origin
# main; a reading that is a bare tag is resolved to its commit); it prints each
# host's reading and what differs. A deploy proves its own commit with
# `--check <that commit>`, so a later merge does not make a good deploy look failed.
#
# One install at a time per checkout: target/deploy.lock holds the pid, as in
# brainwrap's scripts/deploy.sh, and the tracker waits while that pid is alive.
#
# Outcome file (target/deploy-outcome): `result: ok | put back | failed`,
# `commit:`, `time:`, then one `host <name>: <outcome>` line per host.
set -uo pipefail

hosts=(grokrlabs grokr grunkle)
script_file="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")"
repo_root="$(cd "$(dirname "$script_file")/.." && pwd)"
cd "$repo_root" || exit 1
outcome="${WT_DEPLOY_OUTCOME:-target/deploy-outcome}"
host_script="$repo_root/scripts/fleet-install-host.sh"
ssh_opts=(-o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=4)

this_host="$(hostname -s | tr '[:upper:]' '[:lower:]')"
mode=install
case "${1-}" in
  "")
    if [[ $# -gt 0 ]]; then
      echo "usage: scripts/fleet-install.sh [--check [<sha>]]" >&2
      exit 2
    fi
    ;;
  --check)
    mode=check
    if [[ $# -gt 2 || ($# -eq 2 && -z "$2") ]]; then
      echo "usage: scripts/fleet-install.sh --check [<sha>]" >&2
      exit 2
    fi
    want_sha="${2:-}"
    ;;
  -h | --help)
    sed -n '2,29p' "$script_file" | sed 's/^# \{0,1\}//'
    exit 0
    ;;
  *)
    echo "usage: scripts/fleet-install.sh [--check [<sha>]]" >&2
    exit 2
    ;;
esac

origin_url="$(git remote get-url origin)"
# Run one command line on a host: locally for this host, over ssh for the others.
on_host() {
  local host="$1" line="$2"
  if [[ "$host" == "$this_host" ]]; then
    bash -c "$line"
  else
    # shellcheck disable=SC2029 # the line is built here on purpose; the remote shell runs it
    ssh "${ssh_opts[@]}" "$host" "$line"
  fi
}
reachable() {
  [[ "$1" == "$this_host" ]] || ssh "${ssh_opts[@]}" "$1" true >/dev/null 2>&1
}
# The commit text of `wt --version` on a host, one line.
read_version() {
  # shellcheck disable=SC2016 # $HOME and $PATH are meant to expand on the host
  on_host "$1" 'PATH="$HOME/.cargo/bin:$PATH" wt --version' 2>/dev/null | head -n 1
}

# The commit a `wt --version` reading names: the hash in <tag>-<n>-g<hash> or a
# bare hash, else a bare tag resolved through this checkout. Empty when none.
commit_of() {
  local text="$1" last got
  last="${text##* }"
  got="$(printf '%s' "$last" | /usr/bin/grep -Eo -- '-g[0-9a-f]{7,40}$|^[0-9a-f]{7,40}$' | tail -n 1)"
  got="${got#-g}"
  if [[ -z "$got" && -n "$last" ]]; then
    got="$(git rev-parse --verify --quiet "refs/tags/$last^{commit}" || true)"
  fi
  printf '%s' "$got"
}

if [[ "$mode" == check ]]; then
  git fetch --quiet --force --tags origin 2>/dev/null || echo "note: could not refresh tags from origin"
  if [[ -n "$want_sha" ]]; then
    tip="$(git rev-parse --verify --quiet "$want_sha^{commit}")" || {
      echo "$want_sha is not a commit in this checkout"
      exit 1
    }
    echo "expected: ${tip:0:12}"
  else
    tip="$(git ls-remote origin refs/heads/main | cut -c1-40)"
    [[ -n "$tip" ]] || {
      echo "cannot read origin main"
      exit 1
    }
    echo "origin main: ${tip:0:12}"
  fi
  bad=0
  for host in "${hosts[@]}"; do
    if ! reachable "$host"; then
      echo "$host: NOT REACHED"
      bad=1
      continue
    fi
    text="$(read_version "$host")"
    echo "$host: ${text:-no reading}"
    # A -dirty build, no reading or another commit is a difference.
    got="$(commit_of "$text")"
    if [[ "$text" == *-dirty* || ${#got} -lt 7 || ! ("$tip" == "$got"*) ]]; then
      echo "  differs from ${tip:0:12}"
      bad=1
    fi
  done
  exit "$bad"
fi

sha="$(git rev-parse HEAD)"
# Single flight on this checkout: the lock holds a pid, a dead holder's lock is
# taken over, and a run that finds it held exits 3 and writes nothing, leaving the
# outcome file to the deploy that holds it. Every later exit before the outcome is
# written (a refusal below included) leaves `result: failed` for this commit.
lock_file="$repo_root/target/deploy.lock"
mkdir -p "$repo_root/target" "$(dirname "$outcome")"
take_lock() { (set -C && echo "$$" >"$lock_file") 2>/dev/null; }
if ! take_lock; then
  holder="$(cat "$lock_file" 2>/dev/null || true)"
  if [[ -n "$holder" ]] && kill -0 "$holder" 2>/dev/null; then
    echo "another install (pid $holder) holds $lock_file; not starting" >&2
    exit 3
  fi
  unlink "$lock_file" 2>/dev/null || true
  take_lock || {
    echo "could not take $lock_file; not starting" >&2
    exit 3
  }
fi
outcome_written=0
# shellcheck disable=SC2329 # runs through the EXIT trap
finish_run() {
  local rc=$?
  if [[ "$outcome_written" -eq 0 ]]; then
    printf 'result: failed\ncommit: %s\ntime: %s\n' "${sha:0:12}" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >"$outcome"
  fi
  [[ "$(cat "$lock_file" 2>/dev/null)" == "$$" ]] && unlink "$lock_file" 2>/dev/null
  exit "$rc"
}
trap finish_run EXIT

[[ -z "$(git status --porcelain --untracked-files=no)" ]] || {
  echo "this checkout has uncommitted changes; run it on a clean checkout of the merged commit"
  exit 1
}
git fetch --quiet origin main || {
  echo "cannot fetch origin main"
  exit 1
}
git merge-base --is-ancestor "$sha" origin/main 2>/dev/null || {
  echo "$sha is not on origin main; nothing is installed from an unmerged commit"
  exit 1
}

previous="$(read_version "$this_host")"
lines=()
worst=ok
for host in "${hosts[@]}"; do
  if ! reachable "$host"; then
    lines+=("host $host: NOT INSTALLED (not reachable over ssh)")
    worst=failed
    continue
  fi
  out="$(on_host "$host" "bash -s -- $sha '$origin_url'" <"$host_script" 2>&1)"
  rc=$?
  printf '== %s\n%s\n' "$host" "$out"
  result_line="$(printf '%s\n' "$out" | /usr/bin/grep '^RESULT ' | tail -n 1)"
  case "$result_line" in
    "RESULT installed "*) lines+=("host $host: installed ${result_line#RESULT installed }") ;;
    "RESULT put-back "*)
      lines+=("host $host: put back ${result_line#RESULT put-back }")
      [[ "$worst" == ok ]] && worst="put back"
      ;;
    "RESULT failed "*)
      lines+=("host $host: NOT INSTALLED ${result_line#RESULT failed }")
      worst=failed
      ;;
    *)
      lines+=("host $host: NOT INSTALLED (no result line, exit $rc)")
      worst=failed
      ;;
  esac
done

{
  echo "result: $worst"
  echo "commit: ${sha:0:12}"
  echo "previous: ${previous:-unknown}"
  echo "time: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  printf '%s\n' "${lines[@]}"
} >"$outcome"
outcome_written=1
cat "$outcome"
[[ "$worst" == ok ]]
