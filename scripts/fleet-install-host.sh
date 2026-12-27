#!/usr/bin/env bash
# Build one commit of the fork and install it as ~/.cargo/bin/wt on THIS host.
# Run by scripts/fleet-install.sh, locally or over ssh (`bash -s -- <sha> <url>`).
#
#   fleet-install-host.sh <sha> <origin-url>
#
# The build comes from a clean detached checkout of <sha> in this host's own
# state folder, never from ~/repos/worktrunk's working tree, so uncommitted
# files or a checkout that is behind cannot change what is installed.
#
# The new binary replaces the old one only after it shows <sha> in
# `wt --version` and passes a scratch run (wt list, wt switch --create,
# wt remove). The binary in place is kept as wt.previous during the swap and put
# back when the read-back after the swap does not show <sha>; after a good install
# of a different commit it becomes wt.last-good.
#
# Last line on stdout: `RESULT <installed|put-back|failed> <what wt --version prints>`.
# Exit 0 only for installed.
set -uo pipefail

sha="${1:?usage: fleet-install-host.sh <sha> <origin-url>}"
url="${2:?usage: fleet-install-host.sh <sha> <origin-url>}"

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$PATH"
state="$HOME/.local/state/wt-fleet-install"
src="$state/src"
proof="$state/proof-repo"
bin="$HOME/.cargo/bin/wt"
jobs="${WT_INSTALL_JOBS:-}"
if [[ -z "$jobs" ]]; then
  # grokr is the machine Jonathan works on: two cargo jobs at most there.
  [[ "$(hostname -s | tr '[:upper:]' '[:lower:]')" == "grokr" ]] && jobs=2 || jobs=6
fi

say() { printf '%s\n' "$*"; }
finish() {
  say "RESULT $1 $2"
  [[ "$1" == "installed" ]]
  exit $?
}

# What `wt --version` of a binary reports, as one line.
reading() { "$1" --version 2>&1 | head -n 1; }
# A reading that looks like wt: `wt <version>`; anything else is a binary that does not work.
runs() { [[ "$1" == "wt "* ]]; }

# 0 when the reading names the commit. `expected` is what `git describe` prints
# for the checkout being built (a tag alone on a tagged commit, else
# <tag>-<n>-g<sha>, else a bare sha); the reading's last word must be it, or end
# in the commit's own hash. A -dirty build never counts.
names_commit() {
  local text="$1" want="$2" expected="$3" last got
  [[ "$text" == *-dirty* ]] && return 1
  last="${text##* }"
  [[ -n "$expected" && "$last" == "$expected" ]] && return 0
  got="$(printf '%s' "$last" | /usr/bin/grep -Eo -- '-g[0-9a-f]{7,40}$|^[0-9a-f]{7,40}$' | tail -n 1)"
  got="${got#-g}"
  [[ ${#got} -ge 7 ]] || return 1
  [[ "$want" == "$got"* ]]
}

# Single flight on this host: the lock holds a pid; a dead holder's lock is taken over.
lock_file="$state/lock"
mkdir -p "$state" "$HOME/.cargo/bin" || finish failed "cannot create $state"
take_lock() { (set -C && echo "$$" >"$lock_file") 2>/dev/null; }
if ! take_lock; then
  holder="$(cat "$lock_file" 2>/dev/null || true)"
  if [[ -n "$holder" ]] && kill -0 "$holder" 2>/dev/null; then
    finish failed "another install (pid $holder) holds $lock_file"
  fi
  unlink "$lock_file" 2>/dev/null || true
  take_lock || finish failed "cannot take $lock_file"
fi
# shellcheck disable=SC2329 # runs through the EXIT trap
release_lock() { [[ "$(cat "$lock_file" 2>/dev/null)" == "$$" ]] && unlink "$lock_file" 2>/dev/null; }
trap release_lock EXIT

command -v git >/dev/null || finish failed "git not found on this host"
command -v cargo >/dev/null || finish failed "cargo not found on this host (looked in ~/.cargo/bin and /opt/homebrew/bin)"

# 1. A clean detached checkout of exactly <sha>.
if [[ ! -d "$src/.git" ]]; then
  git clone --quiet --no-checkout "$url" "$src" || finish failed "clone of $url failed"
fi
git -C "$src" remote set-url origin "$url"
git -C "$src" fetch --quiet --force --tags origin || finish failed "fetch of origin failed"
git -C "$src" cat-file -e "$sha^{commit}" 2>/dev/null || finish failed "origin does not hold $sha"
git -C "$src" checkout --quiet --force --detach "$sha" || finish failed "checkout of $sha failed"
git -C "$src" clean --quiet -ffdx -e target || finish failed "clean of the build checkout failed"
[[ "$(git -C "$src" rev-parse HEAD)" == "$sha" ]] || finish failed "build checkout is not at $sha"
expected="$(git -C "$src" describe --tags --always)"

# 2. Build it.
say "building $sha with $jobs jobs"
build_log="$state/build.log"
(cd "$src" && CARGO_BUILD_JOBS="$jobs" cargo build --release --locked >"$build_log" 2>&1) ||
  finish failed "cargo build failed: $(tail -n 3 "$build_log" | tr '\n' ' ')"
tail -n 3 "$build_log"
new="$src/target/release/wt"
[[ -x "$new" ]] || finish failed "build produced no target/release/wt"

# 3. Prove it beyond its version.
new_reading="$(reading "$new")"
names_commit "$new_reading" "$sha" "$expected" || finish failed "new build reports '$new_reading', not $sha"
if [[ ! -d "$proof/.git" ]]; then
  mkdir -p "$proof" || finish failed "cannot make the scratch repo $proof"
  git -C "$proof" init --quiet --initial-branch=main || finish failed "cannot init the scratch repo"
  git -C "$proof" -c user.name=proof -c user.email=proof@invalid commit --quiet --allow-empty -m proof ||
    finish failed "cannot commit in the scratch repo"
fi
branch="proof-$$"
# The scratch repo is left as it was found: no proof worktree or branch stays behind.
tidy_proof() {
  (cd "$proof" && "$new" remove "$branch" --yes --force --force-delete >/dev/null 2>&1)
  git -C "$proof" worktree prune >/dev/null 2>&1
  git -C "$proof" branch --quiet -D "$branch" >/dev/null 2>&1
  return 0
}
(
  cd "$proof" || exit 1
  "$new" list >/dev/null 2>&1 || exit 2
  "$new" switch --create "$branch" --yes >/dev/null 2>&1 || exit 3
  "$new" remove "$branch" --yes >/dev/null 2>&1 || exit 4
  # wt remove can return while the removal is still running: wait for the branch to go.
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    git show-ref --quiet --verify "refs/heads/$branch" || exit 0
    sleep 1
  done
  exit 5
) || {
  code=$?
  tidy_proof
  finish failed "new build failed the scratch run (step $code of wt list, wt switch --create, wt remove, branch gone); old binary kept"
}

# 4. Swap, keeping the binary that is in place as wt.previous, then read it back.
# wt.previous is always this run's own copy, so a put-back restores exactly what
# was there; wt.last-good is the last older build that read back correctly and is
# only replaced after a different commit installs.
had_old=0
previous_differs=0
rm_previous() {
  [[ -e "$bin.previous" ]] && unlink "$bin.previous"
  return 0
}
# A wt.previous left by an earlier run that died mid-swap holds the good binary
# when the one in place no longer runs: put it back before anything else.
if [[ -x "$bin.previous" ]] && ! runs "$(reading "$bin")"; then
  mv -f "$bin.previous" "$bin" || finish failed "cannot restore wt.previous left by an earlier run"
fi
rm_previous
if [[ -x "$bin" ]]; then
  had_old=1
  cp -p "$bin" "$bin.previous" || finish failed "cannot keep the old binary as wt.previous"
  current="$(reading "$bin")"
  # Only a binary that runs and reads a different commit becomes wt.last-good.
  if runs "$current" && ! names_commit "$current" "$sha" "$expected"; then
    previous_differs=1
  fi
fi
install -m 755 "$new" "$bin.new" || finish failed "cannot copy the new binary"
mv -f "$bin.new" "$bin" || finish failed "cannot place the new binary"
after="$(reading "$bin")"
if names_commit "$after" "$sha" "$expected"; then
  if [[ $previous_differs -eq 1 ]]; then
    mv -f "$bin.previous" "$bin.last-good" || finish failed "installed, but cannot keep the old binary as wt.last-good"
  fi
  rm_previous
  finish installed "$after"
fi
if [[ $had_old -eq 1 ]]; then
  if mv -f "$bin.previous" "$bin"; then
    finish put-back "read-back '$after' is not $sha; restored $(reading "$bin")"
  fi
  finish failed "read-back '$after' is not $sha and the old binary could not be put back (kept as wt.previous)"
fi
# No old binary to restore: do not leave a binary that failed its read-back in place.
mv -f "$bin" "$bin.rejected" || finish failed "read-back '$after' is not $sha, there was no old binary and the bad one could not be moved aside"
finish failed "read-back '$after' is not $sha and there was no old binary; moved aside as wt.rejected"
