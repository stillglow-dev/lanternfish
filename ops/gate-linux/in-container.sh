#!/bin/sh
# The test step of the Linux tier (R57). Runs inside the test stage of
# ops/gate-linux/Dockerfile, never on the host; scripts/gate-linux.sh
# reads what it writes to /home/lf/out:
#
#   env.txt     key=value: run_id, tree (the source tree's git tree id),
#               git, fs_tmp, fs_target, df_tmp, df_target, uid, arch,
#               case_tmp and case_target (entries left after creating
#               `a` and `A`: 2 on a case-sensitive filesystem),
#               expect_case_sensitive, timeout, kill_binary, packages,
#               guard_timeout, tests_timeout; then, after the steps,
#               df_tmp_end and df_target_end
#   guard.txt   the guard test's output
#   tests.txt   the test run's output
#   status.txt  guard=<exit>, guard_lines=<n>, tests=<exit>,
#               tests_lines=<n>, end=1 once both have run: one of each
#
# Each command runs under coreutils `timeout`, which signals the
# command's whole process group and, 30 s later, kills it. A timeout
# exits 124 (137 when the kill was needed) and is a failure, never a pass.
# This script exits 0 once the files are written, whatever the tests did,
# so that the build can export them: the exit codes are in status.txt,
# and the host script decides.
set -u

src=/home/lf/src
out=/home/lf/out

# First, inside the locked RUN: every source file is newer than anything
# in the target cache mount. The export carries the commit's own time
# (git archive) and COPY keeps it, while cargo judges a path package fresh
# by mtime: without this, a commit older than the last build would be
# tested with that build's binaries (R57 review H1). The lock is taken
# before this script starts, so an earlier run's build has finished.
find "$src" -path "$src/.git" -prune -o -exec touch -h {} + || exit 1

mkdir -p "$TMPDIR" "$out" || exit 1
: >"$out/status.txt" || exit 1

# Entries left in a new directory after creating `a` and `A`.
case_probe() {
  p="$1/lf-case-probe.$$"
  rm -rf "$p"
  if mkdir -p "$p" && : >"$p/a" && : >"$p/A"; then
    ls -A "$p" | wc -l | tr -d ' '
  else
    echo "error"
  fi
  rm -rf "$p"
}

kill_binary=none
for k in /bin/kill /usr/bin/kill /sbin/kill /usr/sbin/kill /usr/local/bin/kill; do
  if [ -e "$k" ]; then kill_binary="$k"; fi
done

mkdir -p "$CARGO_TARGET_DIR"
{
  echo "run_id=${RUN_ID:-}"
  # The snapshot commit of the Dockerfile holds exactly the export, so its
  # tree id is the tested commit's: the host compares it.
  echo "tree=$(git -C "$src" rev-parse 'HEAD^{tree}' 2>&1)"
  echo "git=$(git --version 2>&1)"
  echo "fs_tmp=$(stat -f -c %T "$TMPDIR" 2>&1)"
  echo "fs_target=$(stat -f -c %T "$CARGO_TARGET_DIR" 2>&1)"
  echo "df_tmp=$(df -Pk "$TMPDIR" 2>&1 | tail -1)"
  echo "df_target=$(df -Pk "$CARGO_TARGET_DIR" 2>&1 | tail -1)"
  echo "uid=$(id -u)"
  echo "arch=$(uname -m)"
  echo "case_tmp=$(case_probe "$TMPDIR")"
  echo "case_target=$(case_probe "$CARGO_TARGET_DIR")"
  echo "expect_case_sensitive=${LF_EXPECT_CASE_SENSITIVE:-}"
  echo "timeout=$(command -v timeout || echo none)"
  echo "kill_binary=$kill_binary"
  echo "packages=$PACKAGES"
  echo "guard_timeout=$GUARD_TIMEOUT"
  echo "tests_timeout=$TESTS_TIMEOUT"
} >"$out/env.txt" 2>&1

# What tests leave in the build cache's temp directory (D72): the target
# directory is a cache mount that outlives the run, and tests that keep a
# fixture in a `static` never drop it. Emptied before and after the tests,
# the directory itself kept; the mount is `sharing=locked`, so no other
# run is using it.
clean_tmp() {
  if [ -d "$CARGO_TARGET_DIR/tmp" ] && [ ! -L "$CARGO_TARGET_DIR/tmp" ]; then
    find "$CARGO_TARGET_DIR/tmp" -mindepth 1 -maxdepth 1 -exec rm -rf {} +
  fi
}

# Each step's exit code and its output's line count (a file cut short
# afterwards no longer matches).
step() { # name, time limit, command...
  name="$1" limit="$2"
  shift 2
  timeout --kill-after=30s "$limit" "$@" >"$out/$name.txt" 2>&1
  echo "$name=$?" >>"$out/status.txt"
  echo "${name}_lines=$(wc -l <"$out/$name.txt" | tr -d ' ')" >>"$out/status.txt"
}

clean_tmp
# The guard: fails on a host that folds names, and checks nothing without
# LF_EXPECT_CASE_SENSITIVE=1 (set by the Dockerfile; env.txt records it).
step guard "$GUARD_TIMEOUT" cargo test --locked --offline -p lanternfish-scm --lib -- \
  --exact fetch::tests::expected_case_sensitive_host_is_case_sensitive --nocapture
# PACKAGES is a list of `-p <crate>` words, checked by the host script.
# shellcheck disable=SC2086
step tests "$TESTS_TIMEOUT" cargo test --locked --offline -j "$CARGO_JOBS" $PACKAGES --no-fail-fast
# The disk again, after the steps and before the clean-up: the host judges
# a full disk on this reading, not on the one from before the tests.
{
  echo "df_tmp_end=$(df -Pk "$TMPDIR" 2>&1 | tail -1)"
  echo "df_target_end=$(df -Pk "$CARGO_TARGET_DIR" 2>&1 | tail -1)"
} >>"$out/env.txt" 2>&1
clean_tmp
echo "end=1" >>"$out/status.txt"
# Not a pass: the exit codes are in status.txt.
exit 0
