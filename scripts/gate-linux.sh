#!/usr/bin/env bash
# The Linux tier (R57): one commit's scm and daemon tests in the pinned
# release builder, on Linux.
#
#   scripts/gate-linux.sh [--packages "-p <crate> ..."] [<commit>]
#                                      run it (default HEAD)
#   scripts/gate-linux.sh --plan [--packages ...] [<commit>]
#                                      say what a run would do; run nothing
#   scripts/gate-linux.sh --verdict <run dir>
#                                      read the verdict of a run again
#
# On macOS (where scripts/gate.sh also runs), every mirror is in git's
# reftable format and the filesystem folds case. The shipped image
# runs on Linux: files format, a case-sensitive filesystem, Debian trixie's
# git. This tier runs the tests of that path there. It is not a merge
# gate: run it before a release and when a change touches sync code
# (docs/maintainers.md, "The Linux tier"); `scripts/gate.sh --plan` says when.
#
# It tests a commit, never the working tree: the commit is exported with
# `git archive` (from the repository's top, whatever the directory it is
# called from) into the run directory, so uncommitted files are never
# tested, the caller's checkout is not touched and no worktree is
# registered. The builder image is the one ops/release/builder.digest
# names in that commit, the pin the release build uses; the toolchain is
# the channel of its rust-toolchain.toml. The build is
# ops/gate-linux/Dockerfile of that commit, with --output type=local: no
# image is tagged, nothing is pushed. A builder image that is not present
# locally is pulled by its digest during the build, as scripts/release.sh
# does (there is no pull script under ops/release/); the log says which.
#
# It does not take the merge gate's lock or touch its worktree or build
# cache. Its own build cache is a BuildKit cache mount (id
# lanternfish-gate-linux-target-<arch>, one per architecture) inside
# Docker's disk. Removing it is a
# deliberate act for the operator, not part of this script:
# docker has no command that removes one cache mount, and its prune
# filters reach every cache mount on the machine.
#
# Each run writes $LF_GATE_DIR/linux/<commit>-<time>/: log, out/ (env.txt,
# guard.txt, tests.txt, status.txt), commit, run_id, tree, packages, verdict.
# Verdict lines:
#   LINUX PASS <commit> [scm, daemon; git <version>; <fs>; uid <n>] (<date>, log <path>)
#   LINUX FAIL <commit>: <what> [...] (<date>, log <path>)
#   LINUX BLOCKED <commit>: disk: ...
#   LINUX ERROR <commit>: docker went away during the run; run it again ...
# A pass needs: the output is this run's (run_id) and was built from this
# commit (the container's source tree id is the commit's, and cargo
# compiled each package asked for, and lanternfish-scm for the guard);
# the guard test ran (exactly one) and passed; both filesystems the tests
# write to keep `a` and `A` apart; the tests ran as a user other than
# root; no `kill` binary in the image; every test step exited 0 within its
# time limit; status.txt holds each key once and the outputs are whole
# (their line counts, one `test result` per test program); no line says
# FAILED or carries cargo's error forms; and at least one test passed.
#
# Exit codes:
#   0   pass
#   1   a test failed, timed out, or the build failed (the line says which)
#   2   usage; the commit, its pin, toolchain or Dockerfile is missing or
#       bad; HOME unset; docker, its daemon or buildx is missing; or the
#       daemon went away during the build (a Docker restart): run it again.
#       Nothing needs clearing first: the export is removed on every exit,
#       and the next run touches the sources, so cargo rebuilds the
#       workspace's crates, and any unit a killed build left without its
#       fingerprint (written only when a unit completes) is rebuilt too
#   74  too little free disk to start; a failed build whose log says "No
#       space left on device"; or a failed run that says it while env.txt's
#       df after the steps shows under 2 GB free, or while cargo's or
#       rustc's own `error` line says it and no test line says FAILED (otherwise the words are a test's own
#       output, and the run is an ordinary failure)
#
# Environment:
#   LF_GATE_DIR                  gate state (default $HOME/.cache/lanternfish-gate)
#   LF_GATE_LINUX_MIN_FREE_GB    free GB needed to start (default 30, as the gate)
#   LF_GATE_LINUX_GUARD_TIMEOUT  the guard's limit, for timeout(1) (default 15m)
#   LF_GATE_LINUX_TESTS_TIMEOUT  the test run's limit (default 60m)
#   LF_GATE_LINUX_JOBS           cargo build jobs in the container (default 4)
#   LF_DOCKER                    the docker command (default: docker on PATH)
#   LF_GATE_LINUX_DOCKER_WAIT    seconds a docker call after the build may take
#                                before it is given up (default 30)
set -uo pipefail

# Inside a git hook GIT_DIR and its relatives are set; this script works on
# the repository of its working directory.
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars 2>/dev/null)

GATE_DIR="${LF_GATE_DIR:-}"
if [ -z "$GATE_DIR" ] && [ -n "${HOME:-}" ]; then
  GATE_DIR="$HOME/.cache/lanternfish-gate"
fi
MIN_FREE_GB="${LF_GATE_LINUX_MIN_FREE_GB:-30}"
GUARD_TIMEOUT="${LF_GATE_LINUX_GUARD_TIMEOUT:-15m}"
TESTS_TIMEOUT="${LF_GATE_LINUX_TESTS_TIMEOUT:-60m}"
JOBS="${LF_GATE_LINUX_JOBS:-4}"
DOCKER_WAIT="${LF_GATE_LINUX_DOCKER_WAIT:-30}"
PACKAGES="-p lanternfish-scm -p lanternfish-daemon"
GUARD_TEST="fetch::tests::expected_case_sensitive_host_is_case_sensitive"
STATUS_KEYS="guard guard_lines tests tests_lines end"
# cargo's and rustc's own error lines; git and the tests' output print
# other `error:` lines that mean nothing here.
ERROR_RE='^error(\[E[0-9]+\])?: (could not compile |test failed, to rerun pass |[0-9]+ targets? failed)|^error\[E[0-9]+\]|^error: aborting due to'
# FAILED at the end of a line, after a space or a dot or alone (a test's
# own output can come between `test x ...` and its result), CR or not.
FAILED_RE="(^|[ .])FAILED"$'\r'"?\$"
ENOSPC_RE='[Nn]o space left on device'
# The docker CLI's own words when it loses the daemon mid-build.
DOCKER_GONE_RE='Cannot connect to the Docker daemon|error during connect|rpc error: code = Unavailable'

for d in /usr/local/bin /opt/homebrew/bin; do
  [ -d "$d" ] && PATH="$PATH:$d"
done
export PATH
DOCKER="${LF_DOCKER:-docker}"

usage() {
  sed -n '2,10p' "$0" >&2
  exit 2
}

die() { # message: an error of usage or of the environment
  echo "gate-linux: $1" >&2
  exit 2
}

# Free space on the gate's volume, in whole GB (10^9 bytes), as gate.sh.
# A command killed after a limit (exit 143), for the docker calls after
# the build: a daemon in the middle of a restart may not answer at all.
# macOS has no timeout(1).
bounded() { # seconds, command...
  local s="$1" p
  shift
  "$@" &
  p=$!
  (
    i=0
    while kill -0 "$p" 2>/dev/null; do
      [ "$i" -lt "$s" ] || { kill -TERM "$p" 2>/dev/null; exit 0; }
      sleep 1
      i=$((i + 1))
    done
  ) &
  wait "$p"
}

free_gb() {
  df -Pk "$GATE_DIR" | awk 'NR==2 { printf "%d\n", $4 * 1024 / 1000000000 }'
}

# ---- the verdict, from a run directory alone (no docker; tested by
# scripts/gate-linux-test.sh). Prints the count line, the failed tests and
# the verdict line; returns 0 on a pass, 1 on a failure, 74 on a failure
# that ran out of disk.
kv() { # file, key: the value of the first key=value line
  sed -n "s/^$2=//p" "$1" 2>/dev/null | head -1
}

counts() { # file: "<passed> <failed> <ignored> <results>" over its `test result:` lines
  awk '
    /^test result: / {
      for (i = 1; i <= NF; i++) {
        if ($(i + 1) ~ /^passed;?$/) p += $i
        if ($(i + 1) ~ /^failed;?$/) f += $i
        if ($(i + 1) ~ /^ignored;?$/) g += $i
      }
      n++
    }
    END { printf "%d %d %d %d\n", p, f, g, n }
  ' "$1" 2>/dev/null
}

programs() { # file: the test programs cargo started (Running and Doc-tests lines)
  grep -cE '^ +(Running|Doc-tests) ' "$1" 2>/dev/null
}

# Below this many KB free (2 GB) a directory counts as full: cargo's
# writes of a test binary or a test's temp files need more than that.
LOW_DISK_KB=2000000
low_disk() { # env.txt: "df_target_end 123 KB free" for each low one, or nothing
  local k a
  # The reading after the steps; the one from before the tests only when
  # the run ended before the later one was written.
  for k in df_target df_tmp; do
    if [ -n "$(kv "$1" "${k}_end")" ]; then k="${k}_end"; fi
    a="$(kv "$1" "$k" | awk '{ print $4 }')"
    case "$a" in "" | *[!0-9]*) continue ;; esac
    [ "$a" -ge "$LOW_DISK_KB" ] || printf '%s %s KB free ' "$k" "$a"
  done
}

step_status() { # what, exit code, limit: a reason, or nothing when 0
  case "$2" in
    0) ;;
    "") echo "$1 did not run (no exit status)" ;;
    124) echo "$1 timed out (limit ${3:-?})" ;;
    # timeout's own kill after the limit, or the kernel's for memory.
    137) echo "$1: killed (by the time limit ${3:-?}, or for memory)" ;;
    125 | 126 | 127) echo "$1 could not be started (exit $2)" ;;
    *) echo "$1 failed (exit $2)" ;;
  esac
}

verdict() { # run dir
  local run="$1" out="$1/out" why=() f k n sha short rc label git fs uid pkg
  local tp tf ti tn gp gf gi gn
  sha="$(cat "$run/commit" 2>/dev/null || echo unknown)"
  short="${sha:0:9}"
  # A run that docker abandoned stays an environment failure when read
  # again: its partial output is not a test verdict.
  if [ -f "$run/docker_gone" ]; then
    echo "LINUX ERROR $short: docker went away during the run; run it again ($(cat "$run/docker_gone")) ($(date '+%Y-%m-%d %H:%M'), log $run/log)"
    return 2
  fi
  for f in env guard tests status; do
    [ -f "$out/$f.txt" ] || why+=("no $f.txt in the output")
  done
  if [ "${#why[@]}" -eq 0 ]; then
    # This run's output, built from this commit.
    if [ ! -f "$run/run_id" ]; then
      why+=("no run_id recorded for the run")
    elif [ "$(kv "$out/env.txt" run_id)" != "$(cat "$run/run_id")" ]; then
      why+=("the output is not this run's (run_id differs)")
    fi
    if [ ! -f "$run/tree" ]; then
      why+=("no tree recorded for the commit")
    elif [ "$(kv "$out/env.txt" tree)" != "$(cat "$run/tree")" ]; then
      why+=("the tests ran on another source tree (tree differs)")
    fi
    # The crates the host asked for, as the container ran them.
    if [ ! -f "$run/packages" ]; then
      why+=("no packages recorded for the run")
    elif [ -z "$(kv "$out/env.txt" packages)" ] ||
      [ "$(kv "$out/env.txt" packages)" != "$(cat "$run/packages")" ]; then
      why+=("the tests ran other packages than asked (env.txt: $(kv "$out/env.txt" packages))")
    fi
    grep -qE '^ +Compiling lanternfish-scm v' "$out/guard.txt" ||
      why+=("the guard was not built from this export (no Compiling lanternfish-scm)")
    for pkg in $(kv "$out/env.txt" packages); do
      [ "$pkg" != -p ] || continue
      grep -qE "^ +Compiling $pkg v" "$out/tests.txt" ||
        why+=("the tests were not built from this export (no Compiling $pkg)")
    done

    # What the tests ran on.
    uid="$(kv "$out/env.txt" uid)"
    case "$uid" in
      "") why+=("no uid recorded") ;;
      *[!0-9]*) why+=("uid unreadable: $uid") ;;
      *) [ "$((10#$uid))" -ne 0 ] || why+=("the tests ran as root (uid $uid)") ;;
    esac
    [ "$(kv "$out/env.txt" case_tmp)" = 2 ] ||
      why+=("the temp directory's filesystem folds case (case_tmp=$(kv "$out/env.txt" case_tmp))")
    [ "$(kv "$out/env.txt" case_target)" = 2 ] ||
      why+=("the target directory's filesystem folds case (case_target=$(kv "$out/env.txt" case_target))")
    [ "$(kv "$out/env.txt" expect_case_sensitive)" = 1 ] ||
      why+=("LF_EXPECT_CASE_SENSITIVE was not 1, so the guard checked nothing")
    f="$(kv "$out/env.txt" kill_binary)"
    [ "$f" = none ] || why+=("a kill binary is in the image (${f:-not recorded})")

    # status.txt: each key once, nothing else; the outputs whole.
    n=0
    for k in $STATUS_KEYS; do
      f="$(grep -c "^$k=" "$out/status.txt")"
      [ "$f" -eq 1 ] || why+=("status.txt has $k $f times, not once")
      n=$((n + f))
    done
    [ "$(grep -c '' "$out/status.txt")" -eq "$n" ] || why+=("status.txt has lines of unknown keys")
    for k in guard tests; do
      f="$(kv "$out/status.txt" "${k}_lines")"
      [ "$f" = "$(wc -l <"$out/$k.txt" | tr -d ' ')" ] || why+=("$k.txt is not the output the run wrote (lines)")
    done
    [ "$(kv "$out/status.txt" end)" = 1 ] || why+=("the test step did not finish")

    # The guard: run, passed, and exactly the one test.
    rc="$(step_status "the guard" "$(kv "$out/status.txt" guard)" "$(kv "$out/env.txt" guard_timeout)")"
    [ -z "$rc" ] || why+=("$rc")
    read -r gp gf gi gn <<<"$(counts "$out/guard.txt")"
    if [ "$gp" -ne 1 ] || [ "$gf" -ne 0 ]; then
      why+=("the guard filter ran $gp passing and $gf failing tests, not exactly one passing")
    elif ! grep -qE "^test $GUARD_TEST \.\.\. ok$" "$out/guard.txt"; then
      why+=("the guard test's own line is not in guard.txt")
    fi

    # The tests.
    rc="$(step_status "the tests" "$(kv "$out/status.txt" tests)" "$(kv "$out/env.txt" tests_timeout)")"
    [ -z "$rc" ] || why+=("$rc")
    read -r tp tf ti tn <<<"$(counts "$out/tests.txt")"
    if [ "$tn" -eq 0 ]; then
      why+=("no test results in tests.txt")
    elif [ "$tp" -eq 0 ]; then
      why+=("0 tests passed")
    fi
    [ "$tf" -eq 0 ] || why+=("$tf failed")
    f="$(programs "$out/tests.txt")"
    [ "$f" -eq "$tn" ] || why+=("$f test programs started but $tn reported a result")
    # Whatever the counts and the exit code say.
    f="$(cat "$out/tests.txt" "$out/guard.txt" | grep -cE "$FAILED_RE")"
    [ "$f" -eq 0 ] || why+=("FAILED on $f lines")
    f="$(cat "$out/tests.txt" "$out/guard.txt" | grep -cE "$ERROR_RE")"
    [ "$f" -eq 0 ] || why+=("cargo error lines: $f")
    echo "  tests: $tp passed, $tf failed, $ti ignored ($tn test programs)"
    cat "$out/tests.txt" "$out/guard.txt" | grep -E "$FAILED_RE|$ERROR_RE" |
      tr -d '\r' | sort -u | head -20 | sed 's/^/  /'
  fi

  label="$(kv "$out/env.txt" packages)"
  label="$(printf '%s\n' "${label:-$PACKAGES}" | sed 's/-p lanternfish-//g; s/-p //g' | xargs | sed 's/ /, /g')"
  local when
  when="$(date '+%Y-%m-%d %H:%M'), log $run/log"
  if [ "${#why[@]}" -eq 0 ]; then
    git="$(kv "$out/env.txt" git)"
    git="${git#git version }"
    fs="$(kv "$out/env.txt" fs_tmp)"
    f="$(kv "$out/env.txt" fs_target)"
    [ "$f" = "$fs" ] || fs="$fs, target $f"
    echo "LINUX PASS $short [$label; git $git; $fs; uid $uid] ($when)"
    return 0
  fi
  # A full disk (74) only on evidence about the machine: the recorded df
  # of the target or temp directory is low, or cargo or rustc itself
  # reports it and no test failed. A test's own output that holds the
  # words is an ordinary failure.
  # Pass the logs directly. With pipefail, an early grep -q match can
  # give cat SIGPIPE and turn a successful match into a false negative.
  if [ -r "$out/tests.txt" ] && [ -r "$out/guard.txt" ] &&
    grep -qE "$ENOSPC_RE" "$out/tests.txt" "$out/guard.txt"; then
    f="$(low_disk "$out/env.txt")"
    if [ -z "$f" ] &&
      grep -qE "^error(\[E[0-9]+\])?: .*$ENOSPC_RE" "$out/tests.txt" "$out/guard.txt" &&
      ! grep -qE "$FAILED_RE" "$out/tests.txt" "$out/guard.txt"; then
      f="cargo reports it"
    fi
    if [ -n "$f" ]; then
      echo "LINUX BLOCKED $short: disk: a disk filled up in the container (No space left on device; $f); then: $(printf '%s; ' "${why[@]}" | sed 's/; $//') [$label] ($when)"
      return 74
    fi
    why+=("the output also says No space left on device, but df had room and no cargo error says so: read as a test's own output")
  fi
  echo "LINUX FAIL $short: $(printf '%s; ' "${why[@]}" | sed 's/; $//') [$label] ($when)"
  return 1
}

# ---- arguments
PLAN_ONLY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --plan) PLAN_ONLY=1 ;;
    --packages)
      [ $# -ge 2 ] || usage
      PACKAGES="$2"
      shift
      ;;
    --verdict)
      [ $# -eq 2 ] || usage
      [ -d "$2" ] || die "no such run directory: $2"
      v="$(verdict "${2%/}")"
      rc=$?
      echo "$v"
      exit "$rc"
      ;;
    -*) usage ;;
    *) break ;;
  esac
  shift
done
[ $# -le 1 ] || usage

# The gate directory: absolute (the script moves to the repository's top),
# and nothing buildx's `--output type=local,dest=` would split.
[ -n "$GATE_DIR" ] || die "HOME is unset: set HOME or LF_GATE_DIR"
case "$GATE_DIR" in /*) ;; *) GATE_DIR="$PWD/$GATE_DIR" ;; esac
case "$GATE_DIR" in
  *,* | *\"* | *$'\n'*) die "LF_GATE_DIR must not hold a comma, a quote or a newline: $GATE_DIR" ;;
esac
TOP="$(git rev-parse --show-toplevel 2>/dev/null)" || die "not inside a git repository"
cd "$TOP" || die "cannot enter $TOP"

# --packages: `-p <crate>` pairs and nothing else; the words reach a shell
# inside the container.
set -f
# shellcheck disable=SC2206
words=($PACKAGES)
set +f
[ "${#words[@]}" -gt 0 ] && [ $((${#words[@]} % 2)) -eq 0 ] || die "--packages wants \"-p <crate> ...\": $PACKAGES"
for ((i = 0; i < ${#words[@]}; i += 2)); do
  [ "${words[i]}" = -p ] || die "--packages wants \"-p <crate> ...\": $PACKAGES"
  [[ "${words[i + 1]}" =~ ^[a-z0-9][a-z0-9_-]*$ ]] || die "not a crate name: ${words[i + 1]}"
done
PACKAGES="${words[*]}"
for t in "$GUARD_TIMEOUT" "$TESTS_TIMEOUT"; do
  [[ "$t" =~ ^[0-9]+[smhd]?$ ]] || die "not a time limit for timeout(1): $t"
  # timeout(1) reads 0 as no limit at all.
  [[ ! "$t" =~ ^0+[smhd]?$ ]] || die "a time limit of 0 is no limit: $t"
done
[[ "$JOBS" =~ ^[1-9][0-9]*$ ]] || die "LF_GATE_LINUX_JOBS is not a number: $JOBS"
[[ "$DOCKER_WAIT" =~ ^[1-9][0-9]*$ ]] || die "LF_GATE_LINUX_DOCKER_WAIT is not a number: $DOCKER_WAIT"

REF="${1:-HEAD}"
SHA="$(git rev-parse --verify --quiet "$REF^{commit}")" || die "no such commit: $REF"
SHORT="$(git rev-parse --short=9 "$SHA")"
TREE="$(git rev-parse --verify --quiet "$SHA^{tree}")" || die "no tree for $SHORT"

# ---- the pin, from the commit itself: the builder its release would use.
PIN_FILE=ops/release/builder.digest
BUILDER="$(git show "$SHA:$PIN_FILE" 2>/dev/null)" || die "$SHORT has no $PIN_FILE"
BUILDER="$(printf '%s' "$BUILDER" | tr -d '\r' | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')"
[[ "$BUILDER" =~ ^[a-z0-9][a-z0-9._/:-]*@sha256:[0-9a-f]{64}$ ]] ||
  die "$PIN_FILE at $SHORT is not one image reference pinned by digest: ${BUILDER:0:120}"
# ---- the toolchain, from the commit's rust-toolchain.toml.
TOOLCHAIN="$(git show "$SHA:rust-toolchain.toml" 2>/dev/null |
  sed -n 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' | head -1)"
[[ "$TOOLCHAIN" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] ||
  die "$SHORT has no channel in rust-toolchain.toml (got: ${TOOLCHAIN:-nothing})"
for f in ops/gate-linux/Dockerfile ops/gate-linux/in-container.sh; do
  git cat-file -e "$SHA:$f" 2>/dev/null || die "$SHORT has no $f (it predates the Linux tier: merge main)"
done

STAMP="$(date +%Y%m%d-%H%M%S)"
RUN="$GATE_DIR/linux/$SHORT-$STAMP"
[ ! -e "$RUN" ] || RUN="$RUN-$$" # two runs in one second
RUN_ID="$SHA-$STAMP-$$"
BUILD=(buildx build -f "$RUN/src/ops/gate-linux/Dockerfile" --progress=plain
  --build-arg "BUILDER=$BUILDER" --build-arg "TOOLCHAIN=$TOOLCHAIN" --build-arg "RUN_ID=$RUN_ID"
  --build-arg "PACKAGES=$PACKAGES" --build-arg "GUARD_TIMEOUT=$GUARD_TIMEOUT"
  --build-arg "TESTS_TIMEOUT=$TESTS_TIMEOUT" --build-arg "CARGO_JOBS=$JOBS"
  --output "type=local,dest=$RUN/out" "$RUN/src")

shown() { # words, each one quoted when it holds a blank
  local w out=""
  for w in "$@"; do
    case "$w" in *[[:space:]]*) out="$out '$w'" ;; *) out="$out $w" ;; esac
  done
  printf '%s\n' "${out# }"
}

echo "gate-linux: $SHORT, $(git log -1 --format=%s "$SHA" | cut -c1-72)"
echo "  builder: $BUILDER ($PIN_FILE at $SHORT)"
echo "  toolchain: $TOOLCHAIN (rust-toolchain.toml at $SHORT)"
echo "  export:  git archive $SHORT into $RUN/src (removed after the build)"
echo "  guard:   cargo test --locked --offline -p lanternfish-scm --lib -- --exact $GUARD_TEST (limit $GUARD_TIMEOUT)"
echo "  tests:   cargo test --locked --offline -j $JOBS $PACKAGES --no-fail-fast (limit $TESTS_TIMEOUT)"
echo "  build:   $(shown "$DOCKER" "${BUILD[@]}")"
[ "$PLAN_ONLY" -eq 0 ] || exit 0

# ---- the environment
command -v "$DOCKER" >/dev/null 2>&1 || die "docker not found ($DOCKER); install Docker or set LF_DOCKER"
"$DOCKER" info >/dev/null 2>&1 || die "the docker daemon does not answer (is Docker running?)"
"$DOCKER" buildx version >/dev/null 2>&1 || die "docker buildx is missing"

mkdir -p "$GATE_DIR/linux" || die "cannot create $GATE_DIR/linux"
FREE="$(free_gb)"
if [ "$FREE" -lt "$MIN_FREE_GB" ]; then
  echo "LINUX BLOCKED $SHORT: disk: $FREE GB free, $MIN_FREE_GB needed to start." >&2
  echo "Free space (scripts/gate.sh --clean, old lane build caches; Docker's own disk is the operator's to clear) and run it again." >&2
  exit 74
fi

mkdir -p "$RUN/src" "$RUN/out" || die "cannot create $RUN"
LOG="$RUN/log"
echo "$SHA" >"$RUN/commit"
echo "$RUN_ID" >"$RUN/run_id"
echo "$TREE" >"$RUN/tree"
echo "$PACKAGES" >"$RUN/packages"
# The build runs in the background and is waited for, so that a TERM, INT
# or HUP stops it at once (a trap waits for a foreground child) and the
# export is removed. It is sent TERM: a background job of a script starts
# with INT ignored.
BPID=""
on_signal() {
  if [ -n "$BPID" ]; then
    kill -TERM "$BPID" 2>/dev/null
    wait "$BPID" 2>/dev/null
  fi
  echo "== stopped by a signal" >>"$LOG"
  exit 130
}
trap 'rm -rf "$RUN/src"' EXIT
trap on_signal INT TERM HUP
echo "gate-linux: log $LOG"

{
  echo "== gate-linux $SHA ($(date '+%Y-%m-%d %H:%M:%S'))"
  echo "== builder $BUILDER; toolchain $TOOLCHAIN; tree $TREE"
  echo "== packages $PACKAGES; guard limit $GUARD_TIMEOUT; tests limit $TESTS_TIMEOUT; jobs $JOBS"
  echo "== free disk before: $FREE GB"
  echo "== docker system df before:"
  "$DOCKER" system df 2>&1
  echo "== buildx builder: $("$DOCKER" buildx inspect 2>/dev/null | sed -n 's/^Driver:[[:space:]]*//p' | head -1)"
  if "$DOCKER" image inspect "$BUILDER" >/dev/null 2>&1; then
    echo "== builder image: present locally"
  else
    echo "== builder image: not present locally (or not visible to this buildx driver); the build pulls it by digest, as scripts/release.sh does"
  fi
} >>"$LOG"

if ! git archive --format=tar "$SHA" | tar -x -C "$RUN/src"; then
  echo "LINUX FAIL $SHORT: could not export the commit ($(date '+%Y-%m-%d %H:%M'), log $LOG)" | tee "$RUN/verdict"
  exit 1
fi

echo "== $(shown "$DOCKER" "${BUILD[@]}")" >>"$LOG"
"$DOCKER" "${BUILD[@]}" >>"$LOG" 2>&1 &
BPID=$!
wait "$BPID"
BUILD_RC=$?
BPID=""
echo "== build exit $BUILD_RC" >>"$LOG"
rm -rf "$RUN/src"
{
  echo "== free disk after: $(free_gb) GB"
  echo "== docker system df after:"
  bounded "$DOCKER_WAIT" "$DOCKER" system df 2>&1
} >>"$LOG"

if [ "$BUILD_RC" -ne 0 ]; then
  # Docker restarted under the run (Docker Desktop restarts its VM when a
  # setting such as Rosetta changes): the daemon no longer answers, or the
  # CLI says it lost it. An environment failure, never a test failure.
  if ! bounded "$DOCKER_WAIT" "$DOCKER" info >/dev/null 2>&1 || grep -qE "$DOCKER_GONE_RE" "$LOG"; then
    echo "== docker went away during the run" >>"$LOG"
    echo "build exit $BUILD_RC" >"$RUN/docker_gone"
    echo "LINUX ERROR $SHORT: docker went away during the run; run it again (exit $BUILD_RC) ($(date '+%Y-%m-%d %H:%M'), log $LOG)" | tee "$RUN/verdict"
    exit 2
  fi
  if grep -qE "$ENOSPC_RE" "$LOG"; then
    echo "LINUX BLOCKED $SHORT: disk: the build ran out of space (No space left on device; Docker's disk is full?) ($(date '+%Y-%m-%d %H:%M'), log $LOG)" | tee "$RUN/verdict"
    exit 74
  fi
  echo "LINUX FAIL $SHORT: the image build failed before the tests could report (exit $BUILD_RC) ($(date '+%Y-%m-%d %H:%M'), log $LOG)" | tee "$RUN/verdict"
  exit 1
fi
V="$(verdict "$RUN")"
RC=$?
echo "$V"
echo "$V" | tail -1 >"$RUN/verdict"
exit "$RC"
