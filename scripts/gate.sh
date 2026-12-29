#!/usr/bin/env bash
# The merge gate, one run at a time on a machine.
#
#   scripts/gate.sh [--full] [--stale-ok] [<commit>]
#                                         gate a commit (default: HEAD)
#   scripts/gate.sh --plan [<commit>]     say what a gate of it would run
#   scripts/gate.sh --status              who holds the gate, the last verdicts
#   scripts/gate.sh --clean               delete the gate's build cache
#
# It gates a commit, not a working tree: commit first. The commit is
# checked out in the gate's own worktree and built into the gate's own
# target directory, so every gate on the machine shares one build cache and
# a lane's own cache is not needed for it. Only one gate runs at a time;
# a second caller waits its turn and then runs.
#
# What runs depends on what the commit changes against its merge base with
# main (D58). Gate the commit that merges, so the base is main's tip.
#
#   only docs/ and top-level *.md     the path and licence checks, and the
#                                     tests that read them: of the daemon, which
#                                     hold the documentation checks, of the
#                                     client, and of the release scripts
#   only eval/, ops/, scripts/        the same, every eval/ops/scripts test
#                                     file, which use each other's scripts, and
#                                     the tests of the crates that read there
#   crates/<name>/                    fmt, clippy on the whole workspace, and
#                                     the tests of each changed crate, of every
#                                     crate that depends on it, and of those and
#                                     the script test files that read the sources
#                                     of all (READERS below, as far as
#                                     scripts/test_gate_readers.py sees them)
#   anything else (Cargo.toml,        the full gate: fmt, clippy, every
#   Cargo.lock, the toolchain,        workspace test, every eval/ops/scripts
#   fixtures/, ...), or --full        test file, the path and licence checks
#
# A change to a crate everything depends on is therefore a full gate by
# itself. The gate also runs in full when no full gate has passed in the
# last LF_GATE_FULL_EVERY_H hours, so a scoped gate's blind spot is bounded.
# All steps run even when an earlier one fails, except that tests are
# skipped when clippy fails.
#
# A pass needs proof: the plan is, by its seal, the one that was made; each
# step that it demands ended well, by its own record of that too; tests ran, in a
# command that names every planned crate, and none is counted as failed; every
# planned script test file ran once; no configuration of nextest or cargo hides
# a test (check_config, which also names what the manifests leave out on
# purpose); and the verdict is stored. What cannot be read never counts as
# nothing to do, and what a test prints never counts as the gate's own words:
# each step writes to a file of its own, which the log gets when the step has
# ended.
#
# A pass is of the commit, and of nothing else: every file is compared with the
# commit after the checkout and before the verdict (prove_tree); cargo runs with
# --locked; what the caller's environment and the files above the worktree could
# change is unset, shut out or refused (passes_on, shut_out, check_config), and
# what is allowed but changes what a pass means is named in the verdict; and
# nothing that another build left in the build cache counts (own_builds).
#
# Tests run in parallel under cargo-nextest (D65), with the groups of
# .config/nextest.toml for the tests that must run alone, and the doctests
# under cargo test --doc. Without cargo-nextest on PATH the gate runs
# cargo test, one program after another, and its verdict says so.
#
# The slow set, four seeded fuzz and differential test programs, runs in
# every full gate. A scoped gate runs a program of the set only when the
# change touches what it exercises (the SLOW table below) and names what it
# left to the full gate in its verdict.
#
# A docs re-check: when an ancestor X of the commit has a GATE PASS of its
# own on this machine, the commit adds only merges of main to X, and the
# files that differ between X and the commit are all under docs/ or
# top-level *.md, the gate runs fmt, the documentation scope and the path
# and licence checks, and says "docs re-check of X". X's pass must have been
# measured against the same base branch, not under --stale-ok, and must
# have run everything the commit's own plan would run; the gate keeps that
# record beside each pass (proof/). A pass that was itself a docs re-check
# is never the X of another.
#
# Between a pass and its merge: the lock is released at the verdict, and
# the session that passed fast-forwards main a moment later. A run that
# starts in that moment would be stale seconds after it began. So a run
# that gets the lock looks at the newest verdict: when it is a GATE PASS,
# less than LF_GATE_FF_GRACE_S old, of a commit that contains main's tip
# and is not on main yet, and the run's own commit does not contain it, the
# run waits, lock in hand, until main moves or the grace is over, and only
# then makes the stale test. It adds a bounded wait and changes no verdict.
#
# What the tests leave behind (D72): cargo gives tests a directory in the
# build cache, target/tmp, and many tests keep a shared fixture there that
# is never dropped. nextest runs every test in a process of its own, so
# each test leaves one: 17 GB in a day. The gate empties its own
# target/tmp when it has the lock and again when its run ends, and
# nothing else: see clean_tmp.
#
# A commit that does not contain main's tip cannot merge by fast-forward,
# so its verdict would be of no use. When such a run gets its turn it stops
# at once with GATE STALE and builds nothing (D65): merge main and queue
# again. A commit that is on main is never stale. --stale-ok gates an old
# commit on purpose.
#
# Exit codes:
#   0   every step passed
#   1   a step failed, or has no good outcome on record (the summary names
#       it), or there is no whole plan to go by
#   2   usage, or the commit or the base branch does not exist
#   74  too little free disk, at the start or during the run, or a pass that
#       could not be stored
#   75  another gate held the lock for longer than the wait
#   76  the commit lacks main's tip (GATE STALE); nothing was built
# It never waits for disk space. On 74, 75 or 76 it says why and stops, so
# the caller can report it instead of sleeping.
#
# Environment:
#   LF_GATE_DIR           gate state (default $HOME/.cache/lanternfish-gate)
#   LF_GATE_MIN_FREE_GB   free GB needed to start (default 30, D52)
#   LF_GATE_STOP_FREE_GB  free GB below which a running gate stops (default 10)
#   LF_GATE_WAIT_MIN      minutes to wait for the lock (default 120)
#   LF_GATE_BASE          branch the change is measured against (default main)
#   LF_GATE_FULL_EVERY_H  hours a full pass stays fresh (default 24)
#   LF_GATE_FF_GRACE_S    seconds a fresh pass is given to reach main before
#                         the next run starts (default 180)
#   LF_GATE_LIST_S        seconds the count of the deferred tests may take
#                         after the run before it is stopped (default 120)
#   LF_GATE_SCRIPT_JOBS   script test files run at once (default half the CPUs
#                         this run may use, at least 2)
#   LF_GATE_SCRIPT_S      seconds one script test file may take before it is
#                         stopped and counts as failed (default 3600)
#   LANTERNFISH_DATA      data directory (default $HOME/lanternfish-data)
#   LANTERNFISH_MIN_FREE_GB  floor of the oracle and harness disk guard in
#                         the tests, which run over the fixtures (default 2, D57)
set -uo pipefail

# The braces, closed on the last line: bash reads a script as it runs it, and a
# gate runs for an hour. So it reads this one whole first, and an edit of the file
# in the meantime changes nothing.
{
# A function that the caller exported, or that BASH_ENV made, would stand in for
# a program that the gate runs. (A shell that reads this file with `source` has
# its own on purpose, and --plan gives no verdict.)
v=""
for a in "$@"; do [ "$a" != --plan ] || v=plan; done
if [ -z "$v" ] && [ "${BASH_SOURCE[0]}" = "$0" ]; then
  for v in $(compgen -A function); do unset -f "$v"; done
fi

# Tests make temp directories with the caller's umask. Under 0002 (Ubuntu's
# default) they are group-writable, and the product refuses secrets and git
# there. Only those two write bits are added: a stricter umask stays.
umask g-w,o-w

# Inside a git hook GIT_DIR and its relatives are set; the gate works on
# the repository of its working directory and on its own worktree.
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars 2>/dev/null)
# A replacement (git replace) would show another commit under the same id.
export GIT_NO_REPLACE_OBJECTS=1
unset CDPATH # with it, cd can go elsewhere, and prints where it went
SELF="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/${BASH_SOURCE[0]##*/}"
SELF_ID="$(git hash-object --no-filters "$SELF")" # now: the file may change while the gate runs

[ -n "${HOME:-}" ] || {
  echo "gate: HOME is not set; the gate needs it, also when LF_GATE_DIR is set" >&2
  exit 2
}
GATE_DIR="${LF_GATE_DIR:-$HOME/.cache/lanternfish-gate}"
case "$GATE_DIR" in
  /*) ;;
  *)
    echo "gate: LF_GATE_DIR is not an absolute path: $GATE_DIR" >&2
    exit 2
    ;;
esac
MIN_FREE_GB="${LF_GATE_MIN_FREE_GB:-30}"
STOP_FREE_GB="${LF_GATE_STOP_FREE_GB:-10}"
WAIT_MIN="${LF_GATE_WAIT_MIN:-120}"
BASE_BRANCH="${LF_GATE_BASE:-main}"
FULL_EVERY_H="${LF_GATE_FULL_EVERY_H:-24}"
FF_GRACE_S="${LF_GATE_FF_GRACE_S:-180}"
LIST_S="${LF_GATE_LIST_S:-120}"
SCRIPT_S="${LF_GATE_SCRIPT_S:-3600}"
SCRIPT_JOBS="${LF_GATE_SCRIPT_JOBS:-}"
for v in LF_GATE_SCRIPT_JOBS LF_GATE_SCRIPT_S; do
  [[ -z "${!v:-}" || "${!v}" =~ ^[1-9][0-9]*$ ]] || {
    echo "gate: $v is not a whole number of at least 1: ${!v}" >&2
    exit 2
  }
done
# (08 would be no number to the shell, and no pass ever too old.)
[[ "$FULL_EVERY_H" =~ ^(0|[1-9][0-9]*)$ ]] || {
  echo "gate: LF_GATE_FULL_EVERY_H is not a whole number: $FULL_EVERY_H" >&2
  exit 2
}
FORCE_FULL=0
PLAN_ONLY=0
STALE_OK=0
NEXTEST_PIN=0.9.152
NEXTEST_ALL="--user-config-file none --profile default --ignore-default-filter"
LOCK="$GATE_DIR/lock"
WT="$GATE_DIR/wt"

for d in /opt/homebrew/opt/rustup/bin "$HOME/.cargo/bin" /opt/homebrew/bin; do
  [ -d "$d" ] && PATH="$d:$PATH"
done
export PATH

# What the caller's environment sets for the tools and the tests does not reach
# the run: another profile, retries, a runner, flags or a toolchain could leave
# tests out or change what a failure is; LANTERNFISH_BLESS=1 and its like make a
# test write down what it got as what it wants, and pass; others make a test
# smaller. Kept: where the tools live, how they reach the network, who commits,
# and what changes no test. TOOL_VARS choose the programs that the tests run, or
# ask for more tests: kept, and named in the verdict, and the pass is then no proof
# for a later run. A variable that a test reads and that has none of these prefixes
# is added here (gate-scripts-test.sh looks for one).
TOOL_VARS="LANTERNFISH_GIT LANTERNFISH_RG LANTERNFISH_GREP LANTERNFISH_ZOEKT_BIN LANTERNFISH_ZOEKT_RE2_BIN
  LANTERNFISH_REQUIRE_ZOEKT LANTERNFISH_REQUIRE_ZOEKT_RE2"
passes_on() { # NAME: does this variable reach the run?
  case "$1" in
    CARGO_HOME | CARGO_HTTP_* | CARGO_NET_* | CARGO_REGISTR* | CARGO_BUILD_JOBS | CARGO_TARGET_*_LINKER) ;;
    RUSTUP_HOME | RUSTUP_DIST_* | RUSTUP_UPDATE_ROOT | RUST_BACKTRACE) ;;
    GIT_NO_REPLACE_OBJECTS | GIT_AUTHOR_* | GIT_COMMITTER_* | GIT_EDITOR | GIT_ASKPASS | GIT_TERMINAL_PROMPT) ;;
    GIT_SSL_* | GIT_SSH* | GIT_HTTP_* | GIT_PROXY_* | GIT_CONFIG_GLOBAL | GIT_CONFIG_SYSTEM | GIT_CONFIG_NOSYSTEM) ;;
    LF_GATE_* | LANTERNFISH_DATA | LANTERNFISH_MIN_FREE_GB) ;;
    __CARGO* | CARGO* | RUST* | NEXTEST* | CLIPPY_* | PYTHON* | GIT_*) return 1 ;;
    FORCE_COLOR | CLICOLOR | CLICOLOR_FORCE) return 1 ;; # python's unittest goes by the first
    GCC_COLORS) return 1 ;; # colours what the compiler says; nothing is built by it
    BASH_ENV | ENV | CDPATH | GREP_OPTIONS | LD_PRELOAD | LD_AUDIT | DYLD_INSERT_LIBRARIES) return 1 ;;
    LANTERNFISH_* | LF_* | SB_* | R142A_* | T0_* | *BLESS*)
      # shellcheck disable=SC2086,SC2116
      case " $(echo $TOOL_VARS) " in *" $1 "*) ;; *) return 1 ;; esac
      ;;
  esac
}
# What the build of the crates in C goes by: the caller's choice, as the tools
# above. These are the variables that the build scripts of the locked crates read,
# the crates that help them (cc, pkg-config, vcpkg, and cmake) and the compilers;
# many also with a target or a host in the name, in whatever form
# (CFLAGS_x86_64-unknown-linux-gnu, HOST_CC, X86_64_..._OPENSSL_DIR).
# gate-scripts-test.sh reads the scripts and fails on a variable that is not here.
builds_with() { # NAME: could it change what the crates in C are built to?
  local name="${1#HOST_}"
  name="${name#TARGET_}"
  case "$name" in
    GCC_COLORS) return 1 ;; # see passes_on
    CC | CC_* | CXX | CXX_* | AR | AR_* | RANLIB | RANLIB_* | LD | NM | ML | ML_* | NVCC | NVCC_*) ;;
    CFLAGS | CFLAGS_* | CXXFLAGS | CXXFLAGS_* | CPPFLAGS | CPPFLAGS_* | LDFLAGS | LDFLAGS_*) ;;
    ARFLAGS | ARFLAGS_* | RANLIBFLAGS | RANLIBFLAGS_* | ASFLAGS | ASFLAGS_*) ;;
    CXXSTDLIB* | CRATE_CC_* | CROSS_COMPILE) ;;
    SDKROOT | DEVELOPER_DIR | TOOLCHAINS | *_DEPLOYMENT_TARGET | RC_DEBUG_*) ;;
    CPATH | *_INCLUDE_PATH | LIBRARY_PATH | COMPILER_PATH | LD_RUN_PATH | GCC_* | CCC_* | CLANG_* | LIBCLANG_* | BINDGEN_*) ;;
    SOURCE_DATE_EPOCH | ZERO_AR_DATE | DEPENDENCIES_OUTPUT | SUNPRO_DEPENDENCIES) ;;
    INCLUDE | EXTERNAL_INCLUDE | LIB | LIBPATH | CL | _CL_ | VC*INSTALLDIR | VCToolsInstallDir | VSCMD_*) ;;
    EM_* | EMCC_* | EMCMAKE* | EMMAKE* | WASI_* | WASM_* | ZIG_* | PAUTHTEST_*) ;;
    PKG_CONFIG | PKG_CONFIG_* | *_NO_PKG_CONFIG | SYSROOT | CMAKE | CMAKE_* | VCPKG_ROOT | VCPKGRS_* | NO_VCPKG | *_NO_VCPKG) ;;
    *_STATIC | *_DYNAMIC | *_LIB_DIR | *_INCLUDE_DIR | *OPENSSL_DIR | DEP_*) ;;
    SQLITE_* | SQLITE3_* | LIBSQLITE3_* | SQLCIPHER_* | ZSTD_* | BLAKE3_* | RING_* | PERL_EXECUTABLE) ;;
    LIBC_* | WIND_RELEASE_ID | PORTABLE_ATOMIC_* | TREE_SITTER_* | COUNT_INSTRUCTIONS_TEST) ;;
    *) return 1 ;;
  esac
}
# The names that are set, one a line and sorted, as the environment itself has
# them: also one that is no name to the shell (CFLAGS_x86_64-unknown-linux-gnu),
# and none for a line of a value that looks like a setting (`env` prints such a
# value as it is). With `odd`: those that are no names to the shell, whatever is in
# them (A.b, A+b, 9A, one with a space or a line's end), each with a NUL after it,
# and after the last a `=`, which is no name: so none is told apart from no answer.
env_names() { # [odd]
  python3 -I -c 'import os, re, sys
if sys.argv[1:] == ["odd"]:
    odd = sorted(n for n in os.environb if not re.fullmatch(rb"[A-Za-z_][A-Za-z0-9_]*", n))
    sys.stdout.buffer.write(b"".join(n + b"\0" for n in odd) + b"=\0")
    sys.exit(0)
names = sorted(n for n in os.environb if re.fullmatch(rb"[A-Za-z_][A-Za-z0-9_.-]*", n))
sys.stdout.write("".join(n.decode() + "\n" for n in names))' "$@"
}
is_name() { # NAME: is it one to the shell, as to env_names? (Each letter: a range goes by the locale.)
  case "$1" in
    "" | [0123456789]* | *[!abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_]*) return 1 ;;
  esac
}
# Those of them that the build of the crates in C goes by. Fails when the names
# cannot be had: there is never none (PATH is set above).
build_names() {
  local v names
  names="$(env_names)" && [ -n "$names" ] || return 1
  for v in $names; do ! builds_with "$v" || printf '%s\n' "$v"; done
}
# A name of the environment that is none to the shell (A.b, A-b, A+b, 9A) it
# cannot unset, and gives to all that it starts all the same; bash 3.2 even lists
# it among its own. So when one of them would not pass, the gate starts itself
# anew, with an environment that leaves them out: no step and no tool of the
# gate's own is given one. They are named here, apart from those below, before
# anything else is said, and written as the shell would have to be given them.
# After the names come the list's own last word and how the asking ended (no name
# begins with =): without both the gate does not know that there is none, and ends.
ODD=()
v=""
while IFS= read -r -d '' a; do
  case "$a" in
    =) v="=" ;;
    =*)
      v="$v$a"
      break
      ;;
    *) passes_on "$a" || ODD+=("$a") ;;
  esac
done < <(
  env_names odd
  printf '=%s\0' "$?"
)
[ "$v" = "==0" ] || {
  echo "gate: the names of the caller's variables could not be read: nothing runs" >&2
  exit 2
}
if [ "${#ODD[@]}" -gt 0 ]; then
  echo "gate: the caller's variables that are no names to the shell, and that nothing the gate starts is given:$(printf ' %q' "${ODD[@]}")"
  WITHOUT=()
  for a in "${ODD[@]}"; do WITHOUT+=(-u "$a"); done
  exec env "${WITHOUT[@]}" "${BASH:-bash}" "$SELF" "$@"
fi
DROPPED=""
# By the names that the shell has, and can unset.
for v in $(compgen -e); do
  passes_on "$v" && continue
  is_name "$v" || continue
  unset "$v"
  case "$v" in LANTERNFISH_* | SB_* | R142A_* | T0_* | *BLESS*) DROPPED="$DROPPED $v" ;; esac
done

# Free space on the gate's volume, in whole GB (10^9 bytes, as D52 counts).
free_gb() {
  df -Pk "$GATE_DIR" | awk 'NR==2 { printf "%d\n", $4 * 1024 / 1000000000 }'
}

holder() {
  if [ -f "$LOCK/owner" ]; then cat "$LOCK/owner"; else echo "unknown"; fi
}

mkdir -p "$GATE_DIR/logs" "$GATE_DIR/results"

usage() {
  [ -z "${1:-}" ] || echo "gate: $1" >&2
  sed -n '2,8p' "$SELF" >&2
  exit 2
}
case "${1:-}" in --status | --clean) [ $# -eq 1 ] || usage "$1 takes nothing else: ${*:2}" ;; esac
case "${1:-}" in
  --status)
    if [ -d "$LOCK" ]; then echo "gate: held by $(holder)"; else echo "gate: free"; fi
    echo "free disk: $(free_gb) GB (needs $MIN_FREE_GB to start)"
    # Measured at the end of each run, not here: du over the cache takes
    # minutes, and --status must answer at once.
    if [ -f "$GATE_DIR/cache-size" ]; then
      echo "build cache: $(cat "$GATE_DIR/cache-size")"
    else
      echo "build cache: not measured yet (du -sh $GATE_DIR/target)"
    fi
    if [ -f "$GATE_DIR/last-full" ]; then
      echo "last full pass: $(head -n 1 "$GATE_DIR/last-full" | cut -d' ' -f2-)"
    else
      echo "last full pass: none recorded"
    fi
    echo "last verdicts:"
    # shellcheck disable=SC2012
    ls -t "$GATE_DIR/results" 2>/dev/null | head -5 | while read -r f; do
      echo "  $(cat "$GATE_DIR/results/$f")"
    done
    exit 0
    ;;
  --clean)
    if [ -d "$LOCK" ]; then
      echo "gate: held by $(holder); not cleaning" >&2
      exit 75
    fi
    # The server tests' cached fixtures are read-only: as in clean_tmp.
    [ ! -d "$GATE_DIR/target" ] || find "$GATE_DIR/target" -type d ! -perm -u+w -exec chmod u+w {} + 2>/dev/null
    if ! rm -rf "$GATE_DIR/target"; then
      echo "gate: the build cache could not be deleted whole: $GATE_DIR/target" >&2
      exit 1
    fi
    echo "gate: build cache deleted; $(free_gb) GB free"
    exit 0
    ;;
esac

# An option counts wherever it stands, also after the commit.
REF=""
for a in "$@"; do
  case "$a" in
    --full) FORCE_FULL=1 ;;
    --plan) PLAN_ONLY=1 ;;
    --stale-ok) STALE_OK=1 ;;
    -*) usage "no such option here: $a" ;;
    *)
      [ -z "$REF" ] || usage "one commit at a time: $REF, $a"
      REF="$a"
      ;;
  esac
done
REF="${REF:-HEAD}"
SHA="$(git rev-parse --verify --quiet "$REF^{commit}")" || {
  echo "gate: no such commit: $REF" >&2
  exit 2
}
SHORT="$(git rev-parse --short "$SHA")"
# The tip of the base now. The branch first: a tag of its name would win else.
base_now() {
  git rev-parse --verify --quiet "refs/heads/$BASE_BRANCH^{commit}" ||
    git rev-parse --verify --quiet "$BASE_BRANCH^{commit}"
}
BASE_TIP="$(base_now)" || {
  echo "gate: no such base branch: $BASE_BRANCH (LF_GATE_BASE)" >&2
  exit 2
}
# The repository that this run is of: the directory that all its worktrees share.
# Another clone has a main of its own, and may use the same gate directory.
repository() { # [a directory in it]
  (cd "${1:-.}" && d="$(git rev-parse --git-common-dir)" && [ -n "$d" ] && cd "$d" && pwd -P) 2>/dev/null
}
REPO="$(repository)" && [ -n "$REPO" ] || {
  echo "gate: the repository's directory cannot be told" >&2
  exit 2
}
# Stale: the commit lacks the base's tip and is not itself on the base.
is_stale() {
  ! git merge-base --is-ancestor "$BASE_TIP" "$SHA" &&
    ! git merge-base --is-ancestor "$SHA" "$BASE_TIP"
}
mkdir -p "$GATE_DIR/proof"

# ---- the docs re-check (D65). Looks for a commit X that passed on this
# machine and from which $SHA differs only by merges of main whose net
# effect is on documents. The proof is the list of files that differ; any
# other path, and any doubt, leaves the plan as it was computed.
docs_only_diff() { # X: true when X..SHA changes documents and nothing else
  local f n=0
  while IFS= read -r f; do
    n=$((n + 1))
    case "$f" in
      docs/?*) ;;
      */*) return 1 ;;
      ?*.md) ;;
      *) return 1 ;;
    esac
  done < <(git diff --name-only --no-renames --ignore-submodules=none "$1" "$SHA" || echo "/diff-failed")
  [ "$n" -gt 0 ]
}

proof_get() { # file, key
  sed -n "s/^$2=//p" "$1" | head -1
}

covers() { # X's list, the commit's list: every word of the second is in the first
  local w
  case " $1 " in *" --workspace "*) return 0 ;; esac
  for w in $2; do
    case " $1 " in *" $w "*) ;; *) return 1 ;; esac
  done
  return 0
}

# X's pass ran, against the same base, everything this commit's plan asks.
proof_covers() { # X
  local pf="$GATE_DIR/proof/$1" w
  [ -f "$pf" ] || return 1
  # A record cut short is no record: its last line says it is whole.
  [ "$(tail -1 "$pf")" = "end=1" ] || return 1
  # Nor is one of a gate that did not compare the tree with the commit.
  [ "$(proof_get "$pf" tree)" = "$1" ] || return 1
  # Nor one of a gate that was not the commit's own: it says nothing of the
  # commit by the commit's rules.
  [ "$(proof_get "$pf" gate)" = "$(git rev-parse --verify --quiet "$1:scripts/gate.sh")" ] || return 1
  # Nor one with tools, flags or settings that the caller chose.
  case "$(proof_get "$pf" allowed)" in *"the caller sets"* | *"cargo's configuration"*) return 1 ;; esac
  [ "$(proof_get "$pf" base)" = "$BASE_BRANCH" ] || return 1
  [ "$(proof_get "$pf" lint)" = 1 ] || return 1
  covers "$(proof_get "$pf" tests)" "$TEST_ARGS" || return 1
  covers "$(proof_get "$pf" scripts)" "$SCRIPT_TESTS" || return 1
  # What X left to the full gate, this commit's plan leaves too.
  covers "$(echo "$SLOW_NAMES" | tr -d ,)" "$(proof_get "$pf" slow | tr -d ,)" || return 1
  return 0
}

docs_recheck() {
  RECHECK_OF="" RECHECK_ALLOWED=""
  [ "$STALE_OK" -eq 0 ] || return
  case "$TIER" in scoped:*) ;; *) return ;; esac
  [ "$LINT" = 1 ] || return # nothing to save on a change that is documents already
  local x f
  # shellcheck disable=SC2012
  for f in $(ls -t "$GATE_DIR/results" 2>/dev/null | head -200); do
    x="$f"
    [ "$x" != "$SHA" ] || continue
    case "$x" in *[!0-9a-f]*) continue ;; esac
    [ "${#x}" -eq 40 ] || continue
    grep -q '^GATE PASS ' "$GATE_DIR/results/$f" || continue
    grep -q 'docs re-check' "$GATE_DIR/results/$f" && continue
    git cat-file -e "$x^{commit}" 2>/dev/null || continue
    git merge-base --is-ancestor "$x" "$SHA" || continue
    # Every commit added on top of X is on main, or is a merge.
    [ -z "$(git rev-list --max-parents=1 "$x..$SHA" "^$BASE_TIP" 2>/dev/null || echo fail)" ] || continue
    docs_only_diff "$x" || continue
    proof_covers "$x" || continue
    RECHECK_OF="$(git rev-parse --short "$x")"
    RECHECK_ALLOWED="$(proof_get "$GATE_DIR/proof/$x" allowed)"
    break
  done
  [ -n "$RECHECK_OF" ] || return
  TIER="docs re-check of $RECHECK_OF"
  LINT=fmt
  # All that reads a document, as the plan of a change to one has it (READERS).
  TEST_ARGS="" SCRIPT_TESTS=""
  for f in lanternfish-client lanternfish-daemon; do
    [ ! -f "crates/$f/Cargo.toml" ] || TEST_ARGS="$TEST_ARGS${TEST_ARGS:+ }-p $f"
  done
  for f in ops/quickstart/quickstart-test.sh scripts/check-agent-plugin-test.sh scripts/release-finish-test.sh scripts/release-manifest-test.sh scripts/release-test.sh; do
    [ ! -f "$f" ] || SCRIPT_TESTS="$SCRIPT_TESTS${SCRIPT_TESTS:+ }$f"
  done
  if [ "$RUNNER" = nextest ]; then
    SLOW_FILTER="(package(=lanternfish-daemon) & binary(=sb_import_differential))"
    SLOW_NAMES="sb_import_differential"
  fi
}

# Every script test file under eval/, ops/ and scripts/, listed as the
# plan's script_tests() lists them (one search per pattern, sorted, each file
# once), for the full run that stands in when the plan fails (R32).
all_script_tests() {
  local d p
  for d in eval ops scripts; do
    [ -d "$d" ] || continue
    for p in 'test_*.py' 'test-*.sh' '*-test.sh'; do
      find "$d" -mindepth 1 -name "$p" || exit 1
    done
  done | LC_ALL=C sort -u | paste -sd' ' -
}

plan_fail() { # reason: no plan to go by, and so no pass
  echo "GATE FAIL $SHORT: $1" >&2
  exit 1
}

# ---- what this commit needs (D58). Runs in the tree it is to judge.
# Prints the plan: six lines, and then their seal, the digest of the six. The
# program that makes the plan makes the seal, and compute_plan() takes the
# digest of what it goes by. A plan that lost or changed anything on the way
# is so refused whatever it says, and no check of single lines is needed.
seal_of() { # the plan's six lines
  printf '%s\n' "$@" | python3 -I -c 'import hashlib, sys
print(hashlib.sha256(sys.stdin.buffer.read()).hexdigest())'
}
make_plan() {
  if [ -n "$BASE" ] && [ "$BASE" != "$SHA" ]; then
    git diff --name-only --no-renames --ignore-submodules=none "$BASE" "$SHA"
  fi | WHY_FULL="$WHY_FULL" python3 -I -c '
import hashlib, json, os, subprocess, sys
from pathlib import Path

files = [l.rstrip("\n") for l in sys.stdin if l.rstrip("\n")]
why_full = os.environ.get("WHY_FULL", "")
SCRIPT_DIRS = ("eval", "ops", "scripts")
crates, dirs, root_md = set(), set(), set()
for f in files:
    parts = f.split("/")
    if parts[0] == "crates" and len(parts) > 2:
        crates.add(parts[1])
    elif parts[0] in ("docs",) + SCRIPT_DIRS and len(parts) > 1:
        dirs.add(parts[0])
    elif len(parts) == 1 and f.endswith(".md"):
        root_md.add(f)
    elif not why_full:
        why_full = f + " is outside the scoped rules"
if not files and not why_full:
    why_full = "the commit changes no file"

def script_tests(ds):
    out = set()
    for d in ds:
        for pat in ("test_*.py", "test-*.sh", "*-test.sh"):
            out.update(str(p) for p in Path(d).rglob(pat))
    return sorted(out)

def plan(tier, lint, tests, scripts, slow=()):
    lines = [tier, lint, tests, " ".join(sorted(scripts)),
             " | ".join("(package(=%s) & binary(=%s))" % cb for cb in slow),
             ", ".join(b for _, b in slow)]
    text = "".join(l + "\n" for l in lines).encode(errors="surrogateescape")
    seal = hashlib.sha256(text).hexdigest().encode()
    sys.stdout.buffer.write(text + seal + b"\n")
    sys.exit(0)

# The slow set (D65): seeded fuzz and differential programs that a scoped
# gate leaves to the full gate unless the change touches what they
# exercise. Each row: the crate, its test programs, the crates whose every
# file counts (None: all it depends on), and a test of a path inside the
# crate itself. When in doubt
# a path counts: the lists err wide.
def server_touch(rest):
    if rest.startswith("src/web/"):
        return False
    if rest.startswith("tests/"):
        return (rest.startswith("tests/support/")
                or rest in ("tests/fuzz_qs.rs", "tests/fuzz_canon.rs",
                            "tests/fuzz_oracle.rs"))
    return True

def daemon_touch(rest):
    if rest.startswith("tests/"):
        return (rest.startswith(("tests/common/", "tests/fixtures/sourcebot/"))
                or rest == "tests/sb_import_differential.rs")
    if rest.startswith("src/"):
        return rest.startswith(("src/sbimport", "src/config", "src/github",
                                "src/lib.rs", "src/main.rs"))
    return True

SLOW = [
    # None: every crate the server depends on, from cargo metadata.
    ("lanternfish-server", ("fuzz_qs", "fuzz_canon", "fuzz_oracle"),
     None, server_touch),
    ("lanternfish-daemon", ("sb_import_differential",),
     {"lanternfish-core", "lanternfish-corpus", "lanternfish-scm"},
     daemon_touch),
]

def below(crate):
    # Every crate the given one depends on, directly or not.
    seen, todo = set(), [crate]
    while todo:
        for d in deps.get(todo.pop(), ()):
            if d not in seen and d != crate:
                seen.add(d)
                todo.append(d)
    return seen

def deferred(tests):
    # The slow programs of the crates under test that this change does not touch.
    out = []
    for crate, bins, whole, touch in SLOW:
        if crate not in tests:
            continue
        if whole is None:
            whole = below(crate)
        hit = False
        for f in files:
            parts = f.split("/")
            if parts[0] != "crates" or len(parts) < 3:
                continue
            if parts[1] in whole or (parts[1] == crate and touch("/".join(parts[2:]))):
                hit = True
                break
        if not hit:
            out += [(crate, b) for b in bins]
    return out

if why_full:
    plan("full: " + why_full, "1", "--workspace", script_tests(SCRIPT_DIRS))

meta = json.loads(subprocess.run(
    ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
    check=True, capture_output=True, text=True).stdout)
members = {p["name"] for p in meta["packages"]}
deps = {p["name"]: {d["name"] for d in p["dependencies"]} & members
        for p in meta["packages"]}
unknown = crates - members
if unknown:
    plan("full: " + ", ".join(sorted(unknown)) + " is not a workspace member",
         "1", "--workspace", script_tests(SCRIPT_DIRS))

# Every crate that depends on a changed crate, directly or not.
affected = set(crates)
grew = True
while grew:
    grew = False
    for name, ds in deps.items():
        if name not in affected and ds & affected:
            affected.add(name)
            grew = True

# Tests that read files of the repository outside their own crate: which crates
# and which script test files have some, by what changes. A change under eval/,
# ops/ or scripts/ runs every script test file. scripts/test_gate_readers.py
# fails on a test that reads what no row here has.
READERS = {
    "docs": {"lanternfish-client", "lanternfish-daemon"},
    "*.md": {"lanternfish-daemon"},
    "ops": {"lanternfish-client", "lanternfish-daemon", "lanternfish-index"},
    "scripts": {"lanternfish-client", "lanternfish-daemon", "lanternfish-index"},
    "eval": {"lanternfish-daemon", "lanternfish-server"},
    # The threat model names tests of every crate.
    "crates": {"lanternfish-daemon"},
    # The features that a build of the workspace turns on.
    "crates/*/Cargo.toml": {"lanternfish-index"},
}
SCRIPT_READERS = {
    "docs": ("ops/quickstart/quickstart-test.sh", "scripts/check-agent-plugin-test.sh", "scripts/release-finish-test.sh",
             "scripts/release-manifest-test.sh", "scripts/release-test.sh"),
    "crates": ("scripts/gate-scripts-test.sh", "scripts/gate-test.sh", "scripts/macos-tests-test.sh",
               "scripts/test_gate_readers.py"),
}
readers = set()
for d in dirs:
    readers |= READERS[d]
if root_md:
    readers |= READERS["*.md"]
if crates:
    readers |= READERS["crates"]
if any(f.startswith("crates/") and f.endswith("/Cargo.toml") for f in files):
    readers |= READERS["crates/*/Cargo.toml"]
scripts = set(script_tests(SCRIPT_DIRS)) if dirs & set(SCRIPT_DIRS) else set()
for d in dirs | ({"crates"} if crates else set()):
    scripts |= {f for f in SCRIPT_READERS.get(d, ()) if os.path.exists(f)}
readers = (readers & members) - affected

what = []
if crates:
    extra = len(affected) - len(crates)
    what.append(", ".join(sorted(crates))
                + (" and what depends on it (%d more)" % extra if extra else ""))
what += sorted(dirs) + sorted(root_md)
if readers:
    what.append("checked by the tests of " + ", ".join(sorted(readers)))
tests = affected | readers
plan("scoped: " + "; ".join(what), "1" if crates else "0",
     "--workspace" if tests == members
     else " ".join("-p " + t for t in sorted(tests)),
     scripts, deferred(tests))
  '
}

# Sets what the steps go by, from the sealed plan. Fails when the plan could
# not be printed.
compute_plan() {
  # The lists of test files below are split at spaces, and the shell expands
  # them: another name could stand for a file that was not run.
  local odd d v dirs="" files last lint plan seal nl=$'\n'
  for d in eval ops scripts; do [ ! -d "$d" ] || dirs="$dirs $d"; done
  if [ -n "$dirs" ]; then
    # shellcheck disable=SC2086
    odd="$(LC_ALL=C find $dirs \( -name 'test_*.py' -o -name 'test-*.sh' -o -name '*-test.sh' \) \
      -path '*[!A-Za-z0-9._/+-]*')" || plan_fail "the script test files could not be listed"
    [ -z "$odd" ] || plan_fail "the path of a script test file may hold only A-Z a-z 0-9 . _ / + -: $odd"
  fi
  # By the commit, not the name: in the gate's worktree, or a moment later, the
  # name could be another commit.
  BASE="$(git merge-base "$BASE_TIP" "$SHA" 2>/dev/null || true)"
  WHY_FULL=""
  last="$(head -n 1 "$GATE_DIR/last-full" 2>/dev/null | cut -d' ' -f1)"
  if [ "$FORCE_FULL" -eq 1 ]; then
    WHY_FULL="--full was given"
  elif [ -z "$BASE" ]; then
    WHY_FULL="no merge base with $BASE_BRANCH"
  elif [ "$BASE" = "$SHA" ]; then
    WHY_FULL="the commit is already on $BASE_BRANCH, so there is no change to scope by"
  elif ! [[ "$last" =~ ^[1-9][0-9]*$ ]]; then # no file, or one cut short
    WHY_FULL="no full pass is recorded on this machine"
  elif [ "$(sed -n 's/^repository=//p' "$GATE_DIR/last-full")" != "$REPO" ]; then
    WHY_FULL="the last full pass on this machine is of another clone, with a $BASE_BRANCH of its own"
  elif [ $(($(date +%s) - last)) -ge $((FULL_EVERY_H * 3600)) ]; then
    WHY_FULL="the last full pass is more than $FULL_EVERY_H hours old"
  elif [ "$last" -gt "$(date +%s)" ]; then
    WHY_FULL="the last full pass has a time that is yet to come"
  fi

  if plan="$(make_plan 2>>"$LOG")"; then
    plan="$plan$nl"
    for v in TIER LINT TEST_ARGS SCRIPT_TESTS SLOW_FILTER SLOW_NAMES seal; do
      printf -v "$v" '%s' "${plan%%"$nl"*}"
      plan="${plan#*"$nl"}"
    done
    [ -n "$seal" ] && [ -z "$plan" ] &&
      [ "$(seal_of "$TIER" "$LINT" "$TEST_ARGS" "$SCRIPT_TESTS" "$SLOW_FILTER" "$SLOW_NAMES")" = "$seal" ] ||
      plan_fail "the plan is not the one that was made: its seal does not fit"
  else
    files="$(all_script_tests)" || plan_fail "the script test files could not be listed"
    TIER="full: the plan could not be computed (see the log)" LINT=1 TEST_ARGS=--workspace
    SCRIPT_TESTS="$files" SLOW_FILTER="" SLOW_NAMES=""
  fi
  # The seal says nothing of a plan that was made wrong.
  case "$TIER" in
    "full: "?*) [ -n "$SCRIPT_TESTS" ] || plan_fail "the plan is a full one and names no script test file" ;;
    "scoped: "?*) ;;
    *) plan_fail "the plan is of no known tier: $TIER" ;;
  esac
  case "$LINT" in 0 | 1) ;; *) plan_fail "the plan does not say what to lint: $LINT" ;; esac
  [ -n "$TEST_ARGS" ] || plan_fail "the plan names no crate to test"
  RUNNER="cargo test"
  # What the gate reads of nextest, and the options that it gives, are those of
  # one version. With another there is no verdict; without any, cargo test runs.
  local nextest other=""
  if nextest="$(cargo nextest --version 2>/dev/null)"; then
    RUNNER="nextest"
    nextest="${nextest%%"$nl"*}"
    case "$nextest " in
      "cargo-nextest $NEXTEST_PIN "*) ;;
      *) other="cargo-nextest is not the pinned $NEXTEST_PIN but '$nextest'" ;;
    esac
    [ -z "$other" ] || [ "$PLAN_ONLY" -eq 1 ] ||
      plan_fail "$other: cargo install cargo-nextest --locked --version $NEXTEST_PIN"
  fi
  # cargo test cannot leave a test program out, so without nextest the slow
  # set runs.
  if [ "$RUNNER" != nextest ]; then SLOW_FILTER="" SLOW_NAMES=""; fi
  docs_recheck
  NOTE=""
  # How many programs were left out, so that "left out" in the count line
  # is not read as ignored tests alone (R32).
  SLOW_SAY=""
  if [ -n "$SLOW_NAMES" ]; then
    SLOW_SAY="$(echo "$SLOW_NAMES" | tr ',' '\n' | grep -c .) programs"
    [ "$SLOW_SAY" = "1 programs" ] && SLOW_SAY="1 program"
    NOTE="; slow set deferred to full: $SLOW_NAMES ($SLOW_SAY)"
  fi
  [ "$RUNNER" != nextest ] && [ -n "$TEST_ARGS" ] && NOTE="$NOTE; cargo-nextest absent, tests run one program at a time, and none that skips itself is named"
  [ -z "$other" ] || NOTE="$NOTE; $other: a gate would refuse to run"
  [ "$BASE_BRANCH" != main ] && NOTE="$NOTE; base $BASE_BRANCH@$(git rev-parse --short "$BASE_TIP")"
  [ "$STALE_OK" -eq 1 ] && is_stale && NOTE="$NOTE; stale-ok: lacks $BASE_BRANCH's tip"
  # What is allowed and changes what a pass means.
  local tools="" own
  for v in $TOOL_VARS; do [ -z "${!v:-}" ] || tools="$tools $v"; done
  # By the names in the environment, as the build has them: some are none that the
  # shell knows. An empty one counts, as it can stand before another. (The same in
  # cargo's configuration is named by check_config.)
  own="$(build_names)" || plan_fail "what the caller sets for the crates in C could not be read"
  for v in $own; do tools="$tools $v"; done
  [ -z "$tools" ] || NOTE="$NOTE; the caller sets$tools"
  OWN_GATE="" # the commit's gate, which must be this one for the pass to prove anything later
  own="$(git rev-parse --verify --quiet "$SHA:scripts/gate.sh")" && OWN_GATE="$own" &&
    [ "$SELF_ID" != "$own" ] && NOTE="$NOTE; scripts/gate.sh is not the commit's, so this pass is no proof for a later run"
  # The pass that a docs re-check stands on had tests that skipped themselves.
  [ -z "$RECHECK_ALLOWED" ] || NOTE="$NOTE; $RECHECK_OF passed with: $RECHECK_ALLOWED"
  # What a later docs re-check may rely on: the plan before any note.
  PROOF_LINT="$LINT" PROOF_TESTS="$TEST_ARGS" PROOF_SCRIPTS="$SCRIPT_TESTS" PROOF_SLOW="$SLOW_NAMES"
  PROOF_ALLOWED=""
  CHOSEN="$tools" # by the caller, and not by the commit: such a pass is no proof later
  TIER="$TIER$NOTE"
  # The steps of which each must end well: see step().
  case "$LINT" in
    1) lint="fmt and clippy" DUE="fmt clippy" ;;
    fmt) lint=fmt DUE=fmt ;;
    *) lint=none DUE="" ;;
  esac
  DUE="$DUE build test test-count test-crates"
  [ "$RUNNER" != nextest ] || DUE="$DUE doctest"
  [ -z "$SCRIPT_TESTS" ] || DUE="$DUE script-tests script-count"
  DUE="$DUE paths licences config tree cache"
  # Nothing after this changes what the steps go by.
  readonly LINT TEST_ARGS SCRIPT_TESTS SLOW_FILTER SLOW_NAMES SLOW_SAY RUNNER RECHECK_OF DUE
  echo "== plan: $TIER | lint=$LINT | tests: $TEST_ARGS | files: ${SCRIPT_TESTS:-none}" >>"$LOG"
  printf 'gate: %s\n  lint: %s\n  runner: %s\n  tests: %s\n  test files: %s\n' \
    "$TIER" "$lint" "$RUNNER" "$TEST_ARGS" "${SCRIPT_TESTS:-none}"
}

if [ "$PLAN_ONLY" -eq 1 ]; then
  cd "$(git rev-parse --show-toplevel)" || exit 1
  LOG=/dev/null
  compute_plan || plan_fail "the plan could not be printed"
  # Advice only, no verdict changes (R57): sync code also wants the Linux
  # tier (docs/maintainers.md, "The Linux tier").
  if [ -n "$BASE" ] && [ "$BASE" != "$SHA" ]; then
    CHANGED="$(git diff --name-only --no-renames "$BASE" "$SHA")" ||
      plan_fail "the change could not be read"
    if grep -qE '^(crates/lanternfish-(scm|core)/|crates/lanternfish-daemon/src/(sync|engine|github|gitlab|ado|unquarantine|preflight|run|config|restore|visibility|perms)\.rs$|crates/lanternfish-daemon/tests/|ops/gate-linux/|ops/release/(builder\.digest|Dockerfile|gitconfig)$|Cargo\.lock$|rust-toolchain\.toml$|scripts/gate-linux\.sh$)' <<<"$CHANGED"; then
      echo "  linux tier advised: scripts/gate-linux.sh $SHORT"
    fi
  fi
  exit 0
fi

# ---- the lock: a directory, with the holder's pid inside
take_lock() {
  if mkdir "$LOCK" 2>/dev/null; then
    # An unsigned lock is stale to others after a minute.
    if ! echo $$ >"$LOCK/pid"; then
      rm -rf "$LOCK"
      echo "GATE BLOCKED $SHORT: disk: the lock could not be written in $GATE_DIR" >&2
      exit 74
    fi
    echo "pid $$, commit $SHORT, from $(pwd), since $(date '+%Y-%m-%d %H:%M')" >"$LOCK/owner"
    HAVE_LOCK=1
    return 0
  fi
  # A holder that no longer runs left a stale lock behind. One process at
  # a time may break it, and it looks again once it is the one: without
  # that, a waiter that read the dead pid could remove the lock a new
  # holder had taken meanwhile, and two gates would run (and, since D72,
  # one would empty the other's temp directory).
  # A lock with no pid in it is one whose taker died between making it and
  # signing it; it is stale once it is a minute old.
  local pid
  pid="$(cat "$LOCK/pid" 2>/dev/null || true)"
  if [ -z "$pid" ] && [ -n "$(find "$LOCK" -maxdepth 0 -mmin +1 2>/dev/null)" ]; then
    pid=none
  fi
  if [ -n "$pid" ] && { [ "$pid" = none ] || ! kill -0 "$pid" 2>/dev/null; }; then
    # A breaker that died left its mark: it never holds it a minute.
    find "$LOCK.break" -maxdepth 0 -mmin +1 -exec rmdir {} \; 2>/dev/null
    if mkdir "$LOCK.break" 2>/dev/null; then
      if { [ "$pid" = none ] && [ ! -s "$LOCK/pid" ] && [ -d "$LOCK" ]; } ||
        { [ "$pid" != none ] && [ "$(cat "$LOCK/pid" 2>/dev/null || true)" = "$pid" ] && ! kill -0 "$pid" 2>/dev/null; }; then
        echo "gate: removing a stale lock ($(holder))" >&2
        rm -rf "$LOCK"
      fi
      rmdir "$LOCK.break" 2>/dev/null
    fi
  fi
  return 1
}


# ---- what tests left in the cache's temp directory (D72)
# Removes the entries directly under this gate's own target/tmp, and only
# those, and only while this process holds the lock, so that no other
# gate's test is using it. The gate directory must be given as an absolute
# path and resolve to itself (a name ending in a newline resolves to
# another directory's name: refused), and not to the root or the home
# directory; target and target/tmp must not be links; the removal runs
# from inside the resolved directory, on names relative to it. Anything
# odd: nothing is removed, and one line says why.
HAVE_LOCK=0
clean_tmp() {
  local g t
  [ "${HAVE_LOCK:-0}" = 1 ] && [ "$(cat "${LOCK:-/nonexistent}/pid" 2>/dev/null)" = "$$" ] || return 0
  case "${GATE_DIR:-}" in
    /?*) ;;
    *)
      echo "gate: temp directory not cleaned: the gate directory is not an absolute path" >&2
      return 0
      ;;
  esac
  g="$(cd "$GATE_DIR" 2>/dev/null && pwd -P)" || return 0
  case "$g" in /?*) ;; *) return 0 ;; esac
  if ! [ "$g" -ef "$GATE_DIR" ] || [ "$g" -ef "$HOME" ] || [ "$g" -ef / ]; then
    echo "gate: temp directory not cleaned: $g is not a gate directory of its own" >&2
    return 0
  fi
  [ -e "$g/target/tmp" ] || [ -L "$g/target" ] || [ -L "$g/target/tmp" ] || return 0
  if [ -L "$g/target" ] || [ -L "$g/target/tmp" ] || [ ! -d "$g/target/tmp" ]; then
    echo "gate: temp directory not cleaned: $g/target/tmp is a link or not a directory" >&2
    return 0
  fi
  t="$g/target/tmp"
  (
    cd "$t" 2>/dev/null && [ "$(pwd -P)" = "$t" ] || {
      echo "gate: temp directory not cleaned: $t does not resolve to itself" >&2
      exit 0
    }
    # The cached fixtures' directories are read-only: rm needs them writable.
    # Links are not followed.
    find . -mindepth 1 -type d ! -perm -u+w -exec chmod u+w {} + 2>/dev/null
    find . -mindepth 1 -maxdepth 1 -exec rm -rf {} + 2>/dev/null
  )
  return 0
}

WATCH=""
BUILDING=""  # set while what is in the build cache is not known to be the commit's
STEPS=""     # directory: a file for the output of each step, and `go`
STEP_PID=""  # the step that runs, and its guard
GUARD_PID=""
# Waits until a child has ended. Not `wait`: a signal that stops the gate and
# the child at the same moment can make bash forget that it has reaped the
# child, and then `wait` never returns.
ended() {
  while kill -0 "$1"; do sleep 0.05; done 2>/dev/null
}
# Ends the disk's watcher (its process id) and its sleep. The watcher is stopped
# first, and seen to stand still, before it is asked for its children: one that
# runs could begin its next sleep between that and its end, and nobody would know
# of that sleep. Standing still it cannot go on to stop anything either. STOP and
# KILL: TERM can be ignored, by the gate's caller or by cleanup(), and then is in
# the watcher too.
stop_watch() {
  local sleeper n=0
  [ -n "$1" ] || return 0
  while kill -STOP "$1" 2>/dev/null; do # again: a CONT from elsewhere may come between
    case "$(ps -o stat= -p "$1" 2>/dev/null)" in "" | [TZX]*) break ;; esac
    sleep 0.05
  done
  sleeper="$(pgrep -P "$1" 2>/dev/null)"
  # The sleep first: while its parent stands still, nobody waits for it, and its
  # id is given to no other process.
  # shellcheck disable=SC2086
  [ -z "$sleeper" ] || kill -KILL $sleeper 2>/dev/null
  kill -KILL "$1" 2>/dev/null
  ended "$1"
  # It is not the gate's child: where nobody waits for it, it stays in the table
  # of processes, dead. That is no reason to wait. One that has its KILL and still
  # runs has not had its turn on a busy machine: ten seconds at most.
  while [ -n "$sleeper" ] && [ "$n" -lt 200 ] &&
    ps -o stat= -p "$(tr '\n' ',' <<<"$sleeper" | sed 's/,$//')" 2>/dev/null | grep '^ *[^ ZX]' >/dev/null; do
    n=$((n + 1))
    sleep 0.05
  done
}

# ---- the guard of a step: ends all that the step started, however deep.
# Each step runs in a process group of its own, with a guard beside it that is
# a child of the gate. The guard waits until the file `go` is gone (the step
# ended by itself, the gate was stopped, or the disk is low), the step's time
# is over, or the gate itself is gone, as after KILL. Then the step's group
# gets TERM, so that a runner of tests can end these in order; once the step's
# first process has ended, or its grace is over, all that is left gets TERM,
# and ten seconds later KILL.
#
# What is the step's own: its process group; every process with this run's
# mark in the environment that it was started with; every child, and every
# process group, of one of these; and, as the guard looks every two seconds, a
# process that was one of these at any look. A process is known by its id and
# its start, so an id that the system has given to another is not signalled.
# Only processes of the gate's own user are looked at.
# Only a process that shed all three, its environment, its group and its
# parents, between two looks gets away. macOS has no /proc: ps tells the same,
# but may hide the environment of the system's own programs.
MARK=":$$.$(date +%s).$RANDOM$RANDOM:"
GUARD='
import os, re, signal, subprocess, sys, time

gate, step, limit, grace = (int(a) for a in sys.argv[1:5])
steps, mark = sys.argv[5], sys.argv[6].encode()
# A shorter one could be in the environment or the arguments of anybody.
if not re.fullmatch(rb":%d\.[0-9]{10,}\.[0-9]{2,10}:" % gate, mark):
    sys.exit("== the guard of the step refuses the mark %r: it is not one that this gate makes" % sys.argv[6])
PROC = os.path.exists("/proc/self/stat")


def ps(*args):
    return subprocess.run(["ps"] + list(args), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL).stdout.splitlines()


def table():  # every process of this user: id -> (start, parent, group, dead, marked)
    out = {}
    if PROC:
        for d in os.listdir("/proc"):
            if not d.isdigit():
                continue
            try:
                with open("/proc/%s/stat" % d, "rb") as f:
                    s = f.read().rpartition(b")")[2].split()
                with open("/proc/%s/status" % d, "rb") as f:
                    user = int(re.search(rb"^Uid:\s+(\d+)", f.read(), re.M)[1])
            except OSError:  # it has just ended
                continue
            if user != os.getuid():
                continue
            try:
                with open("/proc/%s/environ" % d, "rb") as f:
                    marked = mark in f.read()
            except OSError:  # not to be read, or just ended
                marked = False
            out[int(d)] = (s[19], int(s[1]), int(s[2]), s[0] in b"ZX", marked)
        return out
    marked = {l.split()[0] for l in ps("-axEww", "-o", "pid=,command=") if mark in l and l.split()}
    for l in ps("-axo", "pid=,ppid=,pgid=,ruid=,stat=,lstart="):
        s = l.split(None, 5)
        if len(s) == 6 and int(s[3]) == os.getuid():
            out[int(s[0])] = (s[5], int(s[1]), int(s[2]), s[4][:1] == b"Z", s[0] in marked)
    return out


known = {}  # the processes of the step seen so far: id -> start
# Their groups: id -> start of the leader, None when that one has ended.
groups = {step: None}


def look(first=False):  # those that still run: id -> start
    t = table()
    if first and step in t and t[step][1] == gate:
        groups[step] = t[step][0]
    for p in list(known):
        if p not in t or t[p][0] != known[p]:
            del known[p]
    # A group outlives its leader. One whose id is another process is not it.
    for g in list(groups):
        if g in t and t[g][0] != groups[g]:
            del groups[g]
    grew = True
    while grew:
        grew = False
        for p, (start, parent, group, _, marked) in t.items():
            if p in known or p in (0, 1, gate, os.getpid()):
                continue
            if marked or parent in known or group in groups:
                known[p] = start
                if group not in t:
                    groups.setdefault(group, None)
                elif group in known:
                    groups[group] = known[group]
                grew = True
    return {p: s for p, s in known.items() if not t[p][3]}


def left():  # a process that forked and ended during a look can hide: look twice
    return look() or (time.sleep(0.01) or look())


def send(procs, sig):
    for p in procs:
        try:
            os.kill(p, sig)
        except OSError:
            pass


def stopped():  # which of the group of the step are, as by reading the terminal
    # (run() ignores the signal for that, and bash 3.2 undoes it for what it starts.)
    out = set()
    for p in known if PROC else ():
        try:
            with open("/proc/%d/stat" % p, "rb") as f:
                s = f.read().rpartition(b")")[2].split()
        except OSError:
            continue
        if s[0] in b"Tt" and int(s[2]) == step:
            out.add(p)
    for l in () if PROC else ps("-axo", "pid=,pgid=,stat="):
        s = l.split()
        if len(s) == 3 and s[2][:1] == b"T" and int(s[1]) == step:
            out.add(int(s[0]))
    return out


def group_of(p):
    try:
        return os.getpgid(p)
    except OSError:
        return None


def end(grace):
    told = {}  # those that got their TERM
    rest = min(grace, 10)
    if step in look():
        try:
            os.killpg(step, signal.SIGTERM)
        except OSError:
            pass
        until = time.monotonic() + grace
        told = {p: s for p, s in look().items() if group_of(p) == step}
        while time.monotonic() < until and step in look():
            time.sleep(0.05)
        if step in look():
            rest = 1  # it had its time, and is not waited for twice
    for sig, wait in (signal.SIGTERM, rest), (signal.SIGKILL, 10):
        until = time.monotonic() + wait
        procs = left()
        while procs and time.monotonic() < until:
            send([p for p in procs if sig == signal.SIGKILL or told.get(p) != procs[p]], sig)
            told.update(procs)
            time.sleep(0.05)
            procs = left()
    if procs:
        print("== the gate could not end: %s" % " ".join(map(str, sorted(procs))), flush=True)


began = looked = time.monotonic()
look(True)
open(steps + "/guarded", "w").close()  # run() asks for it
halted = set()
while os.path.exists(steps + "/go") and os.getppid() == gate:
    time.sleep(0.05)
    now = time.monotonic()
    if limit and now - began >= limit:
        # Said before the first signal: a step may handle it and end well.
        open(steps + "/late", "w").close()
        limit = 0
        end(grace)
    if now - looked >= 2:
        looked = now
        look()
        was, halted = halted, stopped()
        if was & halted:  # not only for a moment
            print("== a process of the step stands still, as one does that reads the terminal: the step is ended", flush=True)
            try:
                os.killpg(step, signal.SIGTERM)
                os.killpg(step, signal.SIGCONT)
            except OSError:
                pass
end(grace if os.getppid() == gate else 1)
'
ON_STOP='trap "" INT TERM HUP; exit 130'
# Runs a command as described above; its output goes where the caller says.
# An exit code 0 counts only with the job's own word for it: the last thing that
# the job's shell does is to write down how the command ended. (The runner of the
# script tests, which takes the shell's place, does the same.) Without that the
# shell was gone before the command had ended, or before what follows it, and the
# 0 is of something else. Nor does it count when no guard watched.
# Told to stop, the job's shell stays until the command has ended: the guard waits
# for the job's first process, and a runner of tests needs that time to end them.
# What was told to stop has not ended well.
RECORD="" # the file for that word
LOST=""   # why the last run() did not believe a 0
run() { # SECONDS it may take (0: any), SECONDS it has to end after TERM, COMMAND...
  local rc limit="$1" grace="$2" stopped=""
  shift 2
  LOST=""
  RECORD="$STEPS/ended"
  rm -f "$RECORD" "$STEPS/guarded" && : >"$STEPS/go" || return 1
  # A signal must not come between a start and the note of its process id.
  trap 'stopped=1' INT TERM HUP
  # Under -m a background job gets a process group of its own.
  set -m
  # With TTIN and TTOU ignored, one that reads the terminal gets an error; else
  # it would be stopped, and the gate would wait for it for ever.
  # In parentheses, not braces: bash 3.2 puts a program that is started with
  # `command`, by whatever function, in the place of the shell of a job in braces.
  # What follows is then never run, and the job ends with that program's exit code.
  (
    trap '' TTIN TTOU
    export GATE_RUN_MARK="${GATE_RUN_MARK:-}$MARK"
    told=""
    trap 'told=1' INT TERM HUP
    "$@"
    rc=$?
    [ -z "$told" ] || [ "$rc" -ne 0 ] || rc=143
    echo "$rc" >"$RECORD"
    exit "$rc"
  ) </dev/null &
  STEP_PID=$!
  # env: always the program, and a child of this shell.
  env python3 -I -c "$GUARD" $$ "$STEP_PID" "$limit" "$grace" "$STEPS" "$MARK" </dev/null >>"$LOG" 2>&1 &
  GUARD_PID=$!
  set +m
  # shellcheck disable=SC2064
  trap "$ON_STOP" INT TERM HUP
  [ -z "$stopped" ] || exit 130
  wait "$STEP_PID"
  rc=$?
  rm -f "$STEPS/go"
  ended "$GUARD_PID"
  STEP_PID="" GUARD_PID=""
  if [ "$rc" -eq 0 ]; then
    case "$(cat "$RECORD" 2>/dev/null)" in
      0) [ -e "$STEPS/guarded" ] || LOST="it ended with 0, and no guard watched over it" rc=1 ;;
      "") LOST="its shell ended with 0 and did not say how the command ended" rc=1 ;;
      *) LOST="its shell ended with 0 and says that the command ended with $(cat "$RECORD")" rc=1 ;;
    esac
  fi
  return "$rc"
}
mine() { # PID: is it (still) a child of this gate?
  [ -n "$1" ] && [ "$(ps -o ppid= -p "$1" 2>/dev/null | tr -d ' ')" = "$$" ]
}
# Set before the lock is asked for, so that a run stopped at any moment
# gives the lock back. It gives back only a lock that is its own.
cleanup() {
  # A second signal does not cut this short: the lock is given back only when
  # nothing of the step runs any more. (Ignored, not trapped: a trap that runs
  # while bash reads a command substitution breaks it.)
  trap '' INT TERM HUP
  local f
  if [ -n "$STEP_PID" ]; then
    rm -f "$STEPS/go"
    ! mine "$GUARD_PID" || ended "$GUARD_PID"
    if mine "$STEP_PID"; then # its guard was killed
      kill -KILL -- "-$STEP_PID" 2>/dev/null
      ended "$STEP_PID"
    fi
    for f in "$STEPS"/*.out; do
      [ ! -f "$f" ] || [ -e "$f.logged" ] || cat "$f" >>"$LOG"
    done
  fi
  stop_watch "$WATCH"
  # What a run that was stopped has built is the commit's too, if its tree is.
  if [ -n "$BUILDING" ] && ! prove_tree end >/dev/null 2>&1; then distrust_tree; elif [ -n "$BUILDING" ]; then
    [ "$MAY" = nothing ] || cache "$MAY"
    cache done
  fi
  [ -z "$STEPS" ] || rm -rf "$STEPS"
  rm -f "$GATE_DIR/verdict.$$"
  if [ "$(cat "$LOCK/pid" 2>/dev/null || true)" = "$$" ]; then
    clean_tmp
    rm -rf "$LOCK"
  fi
  HAVE_LOCK=0
}
trap cleanup EXIT
# shellcheck disable=SC2064
trap "$ON_STOP" INT TERM HUP

# ---- disk, before waiting for anything. What tests left behind is the
# likeliest thing to be in the way: when the gate is free, it is cleared
# first and the disk is measured again.
FREE="$(free_gb)"
if [ "$FREE" -lt "$MIN_FREE_GB" ] && take_lock; then
  clean_tmp
  rm -rf "$LOCK"
  HAVE_LOCK=0
  FREE="$(free_gb)"
fi
if [ "$FREE" -lt "$MIN_FREE_GB" ]; then
  echo "GATE BLOCKED $SHORT: disk: $FREE GB free, $MIN_FREE_GB needed to start." >&2
  echo "Free space (scripts/gate.sh --clean, old lane build caches) and run it again." >&2
  exit 74
fi

DEADLINE=$(($(date +%s) + WAIT_MIN * 60))
SAID=0
until take_lock; do
  if [ "$(date +%s)" -ge "$DEADLINE" ]; then
    echo "GATE BLOCKED $SHORT: lock: still held after $WAIT_MIN min by $(holder)." >&2
    exit 75
  fi
  if [ "$SAID" -eq 0 ]; then
    echo "gate: waiting, up to $WAIT_MIN min, for $(holder)" >&2
    SAID=1
  fi
  sleep 10
done

clean_tmp

# ---- a commit without main's tip cannot merge by fast-forward (D65).
# Checked now, with the lock held, and not when the run joined the queue:
# main may have moved while it waited.
BASE_TIP="$(base_now || echo "$BASE_TIP")"

# ---- a pass that has not reached main yet (see the head of this file)
# When a file was last written, in seconds; fails when that cannot be read.
# GNU's form first: BSD's stat refuses it and prints nothing, while GNU's
# takes BSD's -f for a file system and prints a report before it fails.
mtime() {
  local t
  t="$(stat -c %Y "$1" 2>/dev/null)" || t="$(stat -f %m "$1" 2>/dev/null)" || return 1
  case "$t" in "" | *[!0-9]*) return 1 ;; esac
  echo "$t"
}
pending_pass() { # prints the commit of a fresh pass still on its way to main
  local f x at now age
  # shellcheck disable=SC2012
  f="$(ls -t "$GATE_DIR/results" 2>/dev/null | head -1)"
  [ -n "$f" ] || return 1
  x="$f"
  case "$x" in *[!0-9a-f]*) return 1 ;; esac
  [ "${#x}" -eq 40 ] && [ "$x" != "$SHA" ] || return 1
  grep -q '^GATE PASS ' "$GATE_DIR/results/$f" || return 1
  # A pass whose age cannot be told, for want of its time or of a clock,
  # counts as made when this run began to look.
  now="$(date +%s 2>/dev/null)"
  case "$now" in "" | *[!0-9]*) now="" ;; esac
  if [ -n "$now" ] && at="$(mtime "$GATE_DIR/results/$f")"; then
    age=$((now - at))
  else
    age="$WAITED"
  fi
  [ "$age" -ge 0 ] && [ "$age" -lt "$FF_GRACE_S" ] || return 1
  git cat-file -e "$x^{commit}" 2>/dev/null || return 1
  # On its way to main: it contains main's tip and is not on main.
  [ "$x" != "$BASE_TIP" ] && git merge-base --is-ancestor "$BASE_TIP" "$x" || return 1
  # A run of a commit that already contains it loses nothing by starting.
  git merge-base --is-ancestor "$x" "$SHA" && return 1
  echo "$x"
}
WAITED=0 # seconds slept, so that the wait ends whatever the clock says
if [ "$STALE_OK" -eq 0 ] && PENDING="$(pending_pass)"; then
  echo "gate: $(git rev-parse --short "$PENDING") passed a moment ago and is not on $BASE_BRANCH yet; waiting up to $FF_GRACE_S s for its merge" >&2
  while [ "$WAITED" -lt "$FF_GRACE_S" ] && PENDING="$(pending_pass)"; do
    sleep 3
    WAITED=$((WAITED + 3))
    # Main's tip now, which ends the wait once the pass is merged or can no
    # longer be; the last one known when it cannot be read.
    BASE_TIP="$(base_now || echo "$BASE_TIP")"
  done
fi

if [ "$STALE_OK" -eq 0 ]; then
  if is_stale; then
    echo "GATE STALE $SHORT: $BASE_BRANCH has moved to $(git rev-parse --short "$BASE_TIP"); merge $BASE_BRANCH and queue again (--stale-ok gates it as it is). Nothing was built. ($(date '+%Y-%m-%d %H:%M'))"
    exit 76
  fi
fi

# From here on this run has the last word on the commit: however it ends, an
# older pass of the same commit does not stand in for it.
rm -f "$GATE_DIR/results/$SHA" "$GATE_DIR/proof/$SHA" 2>/dev/null || {
  echo "GATE BLOCKED $SHORT: disk: the older verdict in $GATE_DIR/results could not be removed, so a new one could not be stored" >&2
  exit 74
}

# ---- the commit, in the gate's own worktree
# One that another clone made would give that clone's branches to all that asks
# git from here on: it is made anew, as this repository's.
WT_OF="$(repository "$WT")"
if [ -e "$WT/.git" ] && [ -n "$WT_OF" ] && [ "$WT_OF" != "$REPO" ]; then
  echo "gate: the worktree $WT is that of $WT_OF: made anew"
  rm -rf "${WT:?}"
fi
# No hook of the caller's runs there: one could change files, or give them another
# time (git-restore-mtime).
check_out() {
  if [ -e "$WT/.git" ]; then
    git -c core.hooksPath=/dev/null -C "$WT" checkout -q --detach -f "$SHA"
  else
    git worktree prune
    git -c core.hooksPath=/dev/null worktree add -q -f -f --detach "$WT" "$SHA" # -f -f: one that was killed in this is locked
  fi && git -C "$WT" clean -qffdx && [ "$(repository "$WT")" = "$REPO" ] # -ff: a repository that a test left there too
}
# What a killed run left there, as git's index.lock or a directory without its .git,
# would stop every later run. The gate's lock is held, so the worktree is nobody
# else's: it is made anew, once.
check_out || {
  echo "gate: the worktree $WT cannot be used: made anew"
  rm -rf "${WT:?}" && check_out
} || {
  echo "GATE FAIL $SHORT: could not check the commit out in $WT" >&2
  exit 1
}
cd "$WT" || exit 1

# ---- the tools of the toolchain that the commit names, and no others
# On PATH stands rustup's stand-in for each, or whatever else has the name: a
# script in its place could add a setting that leaves tests out, and give the right
# version all the same. So the directory of the toolchain itself comes first.
# cargo looks for its subcommands in the bin directory of its home before PATH,
# unless PATH has that too: so it is put there, at the end. check_config refuses
# when a tool is still another, or the toolchain is not rustup's own copy.
own_tools() {
  local at home="${CARGO_HOME:-$HOME/.cargo}/bin"
  at="$(rustc --print sysroot)" && [ -n "$at" ] && PATH="$at/bin:$PATH"
  case ":$PATH:" in *":$home:"*) ;; *) PATH="$PATH:$home" ;; esac
}
own_tools

# ---- cargo sees what changed
# cargo builds a crate anew when a file of it is younger than its build. Whatever
# wrote the checkout could have set that time, so it is no proof, and the gate sets
# it by the content alone: what has the content that it had in the run before keeps
# the time that it was given then; all else, a directory too, gets the time of now.
# Without the record of that nothing in the build cache counts.
BUILT="$GATE_DIR/target/.gate-built"
set_times() {
  python3 -I - "$SHA" "$GATE_DIR/times.json" <<'PYTIMES'
import json, os, subprocess, sys, time
commit, record = sys.argv[1:]
try:
    with open(record) as f:
        was = json.load(f)
except (OSError, ValueError):
    was = None
now, times = time.time_ns(), {}
for line in subprocess.run(("git", "ls-tree", "-r", "-t", "-z", "--full-tree", commit),
                           check=True, stdout=subprocess.PIPE).stdout.split(b"\0"):
    if line:
        meta, name = line.split(b"\t", 1)
        name, what = os.fsdecode(name), meta.decode()
        had = (was or {}).get(name)
        times[name] = [what, had[1] if had and had[0] == what else now]
# The record first: were this killed in between, the next run sets the rest.
with open(record + ".new", "w") as f:
    json.dump(times, f)
os.replace(record + ".new", record)
for name, (_, t) in times.items():
    if os.path.lexists(name) and os.lstat(name).st_mtime_ns != t:
        os.utime(name, ns=(t, t), follow_symlinks=False)
sys.exit(1 if was is None else 0)
PYTIMES
}
set_times || rm -f "$BUILT"
# git keeps the times too, and would not check the next commit out over a file that
# is marked assume-unchanged and has another.
git update-index -q --really-refresh >/dev/null 2>&1 || :

export CARGO_TARGET_DIR="$GATE_DIR/target" CARGO_BUILD_BUILD_DIR="$GATE_DIR/target"
# Empty: whatever cargo's configuration names, no program stands before rustc.
# (cargo clippy sets the second for itself.)
export RUSTC_WRAPPER="" RUSTC_WORKSPACE_WRAPPER=""
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
# What cargo and nextest print is read: the counts, and that cargo had to wait for
# another build. So every setting of cargo's [term] table has its value here, which
# comes before that of any configuration file; the caller's own variables are gone
# (passes_on). check_config refuses a setting of that table that is not named here.
# nextest goes by these too, and by no configuration of the user's (NEXTEST_ALL).
export CARGO_TERM_QUIET=false CARGO_TERM_VERBOSE=false CARGO_TERM_COLOR=never NO_COLOR=1
export CARGO_TERM_HYPERLINKS=false CARGO_TERM_UNICODE=false
export CARGO_TERM_PROGRESS_WHEN=never CARGO_TERM_PROGRESS_WIDTH=80 CARGO_TERM_PROGRESS_TERM_INTEGRATION=false
export LANTERNFISH_DATA="${LANTERNFISH_DATA:-$HOME/lanternfish-data}"
export LANTERNFISH_MIN_FREE_GB="${LANTERNFISH_MIN_FREE_GB:-2}"

LOG="$GATE_DIR/logs/$SHORT-$(date +%Y%m%d-%H%M%S)-$$.log"
LOW="$GATE_DIR/low-disk.$$"
rm -f "$LOW"
# With the lock held, what a killed gate left there is nobody's.
rm -rf "$GATE_DIR"/steps.*
mkdir "$GATE_DIR/steps.$$" || {
  echo "GATE FAIL $SHORT: could not make $GATE_DIR/steps.$$" >&2
  exit 1
}
STEPS="$GATE_DIR/steps.$$"
echo "gate: $SHORT, log $LOG"
[ -z "$DROPPED" ] || echo "gate: the caller's variables that do not reach the checks:$DROPPED"

# ---- the tree is the commit's
# prove_tree start|end: compares the worktree with the commit, and says what
# differs, a line for each. It hashes the files itself: marks in the index
# (skip-worktree, assume-unchanged), the times that git keeps there, filters and
# git's configuration do not count. HEAD is the commit; the index lists the
# commit's files; each has the commit's content and mode. At the start there is
# nothing else. At the end there may be what the commit's .gitignore files name;
# any other new file is a difference too: cargo builds a new file in tests/, and
# a check can read it, so the run was not one of the commit alone. At the end a
# file must also be the one that was there at the start, not written again: the
# steps may have seen something else in between. Times that can be set back do not
# count: the system sets a file's ctime when it is written, moved, or given
# another time. A file or a directory that was moved away for a while also shows in
# the directory that holds it, which no step may change, but for what a .gitignore
# names.
prove_tree() {
  python3 -I - "$1" "$SHA" "$STEPS" <<'PYTREE'
import hashlib, json, os, stat, subprocess, sys

when, commit, steps = sys.argv[1:]
env = dict(os.environ, GIT_NO_REPLACE_OBJECTS="1", GIT_OPTIONAL_LOCKS="0")
own = dict(env, GIT_INDEX_FILE="%s/index.%s" % (steps, when))
wrong = []


def say(name, what):
    name = os.fsdecode(name)
    wrong.append(name if name.isprintable() else json.dumps(name))
    print("  not the commit's: %s: %s" % (wrong[-1], what))


def git(*args, env=env):
    return subprocess.run(
        ("git", "-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false", "-c", "core.sparseCheckout=false") + args,
        env=env, check=True, stdout=subprocess.PIPE).stdout


def names(*args):
    return [n for n in git("ls-files", "-z", "--others", *args, env=own).split(b"\0") if n]


top = git("rev-parse", "--show-toplevel").rstrip(b"\n")
if not os.path.samefile(top, "."):
    say("the worktree", "it is that of " + os.fsdecode(top))
head = git("rev-parse", "--verify", "HEAD^{commit}").decode().strip()
if head != commit:
    say("HEAD", "it is " + head)

tree = {}
for line in git("ls-tree", "-r", "-z", "--full-tree", commit).split(b"\0"):
    if line:
        meta, name = line.split(b"\t", 1)
        mode, _, oid = meta.split()
        tree[name] = (mode, oid)
index = {}
for line in git("ls-files", "-s", "-z").split(b"\0"):
    if line:
        meta, name = line.split(b"\t", 1)
        mode, oid, stage = meta.split()
        index[name] = (mode, oid) if stage == b"0" else None
for name in sorted(set(tree) | set(index)):
    if index.get(name) != tree.get(name):
        say(name, "the index has another entry" if name in tree and name in index
            else "it is not in the index" if name in tree else "only the index has it")

stamps = {}
for name, (mode, oid) in sorted(tree.items()):
    try:
        st = os.lstat(name)
        if stat.S_ISLNK(st.st_mode):
            now, data = b"120000", os.readlink(name)
        elif stat.S_ISREG(st.st_mode):
            now = b"100755" if st.st_mode & stat.S_IXUSR else b"100644"
            with open(name, "rb") as f:
                data = f.read()
        else:
            say(name, "it is no file")
            continue
    except OSError as e:
        say(name, e.strerror)
        continue
    h = hashlib.sha256() if len(oid) == 64 else hashlib.sha1()
    h.update(b"blob %d\0" % len(data) + data)
    if h.hexdigest().encode() != oid:
        say(name, "other content")
    elif now != mode:
        say(name, "mode %s, not %s" % (now.decode(), mode.decode()))
    stamps[os.fsdecode(name)] = [st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns]

dirs = {b"."}
for name in tree:
    while b"/" in name:
        name = name.rpartition(b"/")[0]
        dirs.add(name)
held = {}
for name in sorted(dirs):
    try:
        st = os.lstat(name)
    except OSError:  # its files are named above
        continue
    if not stat.S_ISDIR(st.st_mode):
        say(name + b"/", "it is no directory")
    held[os.fsdecode(name)] = [st.st_ino, st.st_mtime_ns, st.st_ctime_ns]

git("read-tree", commit, env=own)
record = steps + "/tree.start"
if when == "start":
    for name in names():
        say(name, "the commit has no such file")
    with open(record, "w") as f:
        json.dump([stamps, held], f)
else:
    with open(record) as f:
        was, had = json.load(f)
    for name in sorted(stamps):
        if was.get(name) != stamps[name] and name not in wrong:
            say(name, "it was written during the run")
    # A new .gitignore could hide itself and more.
    new = set(names("--exclude-per-directory=.gitignore"))
    new |= {n for n in names() if os.path.basename(n) == b".gitignore"}
    for name in sorted(new):
        say(name, "it appeared during the run, and no .gitignore of the commit names it")
    # A directory that holds something the commit has not has changed for that: what
    # a .gitignore names, or an empty directory, as nextest makes one.
    ours = {}
    for name in list(tree) + list(dirs - {b"."}):
        ours.setdefault(os.path.dirname(name) or b".", set()).add(os.path.basename(name))
    added = {os.fsdecode(d) for d in dirs if os.path.isdir(d) and set(os.listdir(d)) - ours.get(d, set()) - {b".git"}}
    for name in sorted(held):
        ino, mtime, ctime = had.get(name, (0, 0, 0))
        if held[name] == [ino, mtime, ctime]:
            continue
        if name in added and held[name][0] == ino and held[name][1] != mtime:
            continue
        if not any(name == "." or w.startswith(name + "/") for w in wrong):
            say(os.fsencode(name) + b"/", "something in it was made, moved or removed during the run")
with open(steps + "/tree.wrong", "w") as f:
    more = len(wrong) - 5
    f.write(", ".join(wrong[:5]) + (" and %d more" % more if more > 0 else ""))
sys.exit(1 if wrong else 0)
PYTREE
}
# After a difference: without its index git writes every file of the next checkout
# anew, whatever was marked or kept there.
distrust_tree() {
  local index
  [ "$(git rev-parse --show-toplevel 2>/dev/null)" -ef "$WT" ] &&
    index="$(git rev-parse --git-path index)" && rm -f "$index"
}
not_the_commit() { # VERDICT: says it, and stores it
  VERDICT="GATE FAIL $SHORT: $1 ($(date '+%Y-%m-%d %H:%M'), log $LOG)"
  printf '%s\n' "$VERDICT" >"$GATE_DIR/results/$SHA"
  echo "$VERDICT" >&2
  exit 1
}
prove_tree start >"$STEPS/tree.out" 2>&1 || {
  tee -a "$LOG" <"$STEPS/tree.out" >&2
  distrust_tree
  not_the_commit "tree: the checkout in $WT is not the commit: $(cat "$STEPS/tree.wrong" 2>/dev/null || echo "it could not be compared"); the next run writes it anew"
}

# ---- what lies above the worktree
# clippy and rustfmt look for their settings from each crate upwards, to the
# root, and rustfmt then in the home directory: a file there could allow what the
# commit forbids. The first one found counts, so an empty one is put just above
# the worktree; the commit's own come before it. (cargo reads all: check_config.)
shut_out() {
  local f
  for f in clippy rustfmt; do
    # One that is there and empty stays as it is: clippy checks all crates anew
    # when its settings are younger than what it did.
    [ ! -e "$GATE_DIR/$f.toml" ] && [ ! -L "$GATE_DIR/$f.toml" ] && [ ! -L "$GATE_DIR/.$f.toml" ] &&
      [ -f "$GATE_DIR/.$f.toml" ] && [ ! -s "$GATE_DIR/.$f.toml" ] && continue
    rm -rf "${GATE_DIR:?}/$f.toml" "$GATE_DIR/.$f.toml" && : >"$GATE_DIR/.$f.toml" || return 1
  done
}
shut_out || not_the_commit "could not write the empty settings of clippy and rustfmt in $GATE_DIR"

# ---- what another build left in the build cache
# cargo takes a crate for built when no source is younger than the build, and
# does not tell apart two checkouts that share a target directory. So a build of
# another commit there, by anyone but the gate, would be tested in place of this
# one. A run that ends in order marks the time.
# Not every crate of the registry tells cargo what its build script reads: one
# that compiles C may name CC and CFLAGS and go by CFLAGS_<target> too, and cargo
# then keeps its objects when that one comes or goes. So the mark also records
# what the caller sets for such builds (the names of builds_with with their
# values, as a digest).
# The cache counts for one thing alone: a mark that is there, older than now,
# with the record of what the caller sets now, and no build younger than it. In
# every other case every crate is built anew, those of the registry too. A run
# has no mark while it builds, so a run that was killed, or whose builds were not
# known to be its own at the end, leaves none, and nobody knows what was set for
# the builds that it left: they are not told apart from those of someone else.
builds() { # [find's tests]: when cargo began each build, in either layout of its directory
  find "$CARGO_TARGET_DIR" -maxdepth 6 -path "$CARGO_TARGET_DIR/tmp" -prune -o -name invoked.timestamp "$@" -print
}
BUILT_WITH="" # what this run's builds go by, for the mark
build_settings() {
  local names
  names="$(build_names)" || return 1
  # shellcheck disable=SC2086
  python3 -I -c 'import hashlib, os, sys
h = hashlib.sha256()
for name in sys.argv[1:]:
    name = os.fsencode(name)
    h.update(name + b"\0" + os.environb[name] + b"\0")
print(h.hexdigest())' $names
}
# The clearing, with cargo's locks in hand, as `cache` below looks: one that is
# taken is a build that still runs there (of a gate that was killed, or someone's
# own), and then nothing is cleared. The files of the locks stay, also while the
# rest goes: a build that holds one, or waits for one, has that file open, and
# cargo would make another in its place and build beside it, each with a lock
# of its own. So a build that begins while this runs waits, and `cache` finds it.
clear_builds() { # the target directory; says "another build runs in it" and fails when it is so
  python3 -I - "$1" <<'PYCLEAR'
import fcntl, glob, os, shutil, sys

top = sys.argv[1]


def lock(name):
    return name.startswith(".cargo") and name.endswith("lock")


locks = []
for name in glob.glob(glob.escape(top) + "/*/.cargo*lock") + glob.glob(glob.escape(top) + "/*/*/.cargo*lock"):
    f = open(name)
    try:
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        print("another build runs in it")
        sys.exit(1)
    locks.append(f)


def clear(path):
    if os.path.islink(path) or not os.path.isdir(path):
        if os.path.lexists(path):
            os.unlink(path)
    else:
        shutil.rmtree(path)


for path in glob.glob(glob.escape(top) + "/*/.fingerprint") + glob.glob(glob.escape(top) + "/*/build"):
    clear(path)
debug = os.path.join(top, "debug")
if os.path.islink(debug) or not os.path.isdir(debug):
    clear(debug)
else:
    for e in list(os.scandir(debug)):
        if not (lock(e.name) and e.is_file(follow_symlinks=False)):
            clear(e.path)
    try:
        os.rmdir(debug)  # when no lock is in it: one that comes now keeps it there
    except OSError:
        pass
PYCLEAR
}
own_builds() { # fails with 3 when another build runs there, and has then cleared nothing
  local t="$CARGO_TARGET_DIR" all young why
  : >"$STEPS/now" || return 1
  if [ -d "$t/debug" ]; then
    all="$(builds)" || return 1
    if [ -f "$BUILT" ] && [ "$(cat "$BUILT")" = "$BUILT_WITH" ] && [ -n "$all" ] && [ -z "$(find "$BUILT" -newer "$STEPS/now")" ] &&
      young="$(builds -newer "$BUILT")" && [ -z "$young" ]; then :; else
      if [ -f "$BUILT" ] && [ "$(cat "$BUILT")" != "$BUILT_WITH" ]; then
        why="gate: the build cache is not known to be built with what the caller sets now for the crates in C: every crate is built anew"
      else
        why="gate: the build cache is not as a gate left it: every crate is built anew"
      fi
      clear_builds "$t" >"$STEPS/clear.out" 2>&1 || {
        { echo "== cache (clear):" && cat "$STEPS/clear.out"; } >>"$LOG"
        [ "$(tail -n 1 "$STEPS/clear.out")" = "another build runs in it" ] || return 1
        return 3
      }
      echo "$why"
    fi
  fi
  # No mark while this run builds: it could be killed.
  rm -f "$BUILT"
}
BUILT_WITH="$(build_settings)" && [ -n "$BUILT_WITH" ] || not_the_commit "what the caller sets for the crates in C could not be read"
own_builds
case $? in
  0) ;;
  3) not_the_commit "cache: the build cache is not known to be the gate's own: another build runs in it" ;;
  *) not_the_commit "could not clear the build cache in $CARGO_TARGET_DIR" ;;
esac

# ---- nobody else builds in the build cache while the gate runs
# The same trap, sprung in the middle of a run: after cargo has built the tests
# and before the last of them has run, another build can put its programs in the
# place of the commit's. cargo's own lock is free then. So what is in the cache is
# noted at the end of each step, and the next step has to find it so:
#   cache nothing   there is what was noted, no more and no less
#   cache more      nothing that was noted has changed; there may be more
#   cache any       after a step that builds, which held cargo's lock meanwhile
#   cache done      as `nothing`, and the mark is written that all is a gate's,
#                   with what the caller sets for the crates in C (own_builds)
# Each looks with cargo's locks in hand: when one is taken, someone builds there.
# Not looked at: what the tests and nextest write (tmp/, nextest/) and cargo's
# note of the compiler. What is directly in debug/ and debug/examples/ is compared
# by content: at each call cargo may write its lists of sources there again, with
# the same words, and on macOS copies the programs.
cache() { # nothing|more|any|done; succeeds when it is so
  [ ! -e "$STEPS/foreign" ] || return 1
  python3 -I - "$1" "$CARGO_TARGET_DIR" "$STEPS/cache.json" "$BUILT" "$BUILT_WITH" >"$STEPS/cache.out" 2>&1 <<'PYCACHE' ||
import fcntl, glob, hashlib, json, os, sys

may, top, record, mark, built_with = sys.argv[1:]
locks = []
for name in glob.glob(glob.escape(top) + "/*/.cargo*lock") + glob.glob(glob.escape(top) + "/*/*/.cargo*lock"):
    f = open(name)
    try:
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        print("another build runs in it")
        sys.exit(1)
    locks.append(f)

now = {}


def look(path, depth):
    try:
        entries = list(os.scandir(path))
    except FileNotFoundError:
        return
    for e in entries:
        if e.name.startswith(".cargo") and e.name.endswith("lock"):
            continue
        if depth == 0 and e.name in ("tmp", "nextest", ".rustc_info.json", os.path.basename(mark)):
            continue
        if e.is_dir(follow_symlinks=False):
            look(e.path, depth + 1)
            continue
        st = e.stat(follow_symlinks=False)
        seen = [st.st_ino, st.st_size, st.st_mtime_ns]
        if (depth == 1 or depth == 2 and os.path.basename(path) == "examples") and e.is_file(follow_symlinks=False):
            h = hashlib.sha256()
            with open(e.path, "rb") as f:
                while part := f.read(1 << 20):
                    h.update(part)
            seen = h.hexdigest()
        now[os.path.relpath(e.path, top)] = seen


look(top, 0)
if may != "any":
    with open(record) as f:
        was = json.load(f)
    other = {n for n in was if now.get(n) != was[n]}
    if may != "more":
        other |= set(now) - set(was)
    if other:
        print("%d files there are not as the gate's own build left them, %s among them" % (len(other), min(other)))
        sys.exit(1)
with open(record + ".new", "w") as f:
    json.dump(now, f)
os.replace(record + ".new", record)
if may == "done":
    os.makedirs(top, exist_ok=True)
    with open(mark, "w") as f:
        f.write(built_with + "\n")
PYCACHE
    { tail -n 1 "$STEPS/cache.out" | grep . || echo "it could not be looked at"; } >"$STEPS/foreign"
  [ ! -s "$STEPS/cache.out" ] || {
    { echo "== cache ($1):" && cat "$STEPS/cache.out"; } >>"$LOG"
    return 1
  }
}
MAY=nothing # what the step that runs may do there
# A step that calls cargo. What it left is noted as soon as cargo has ended, still
# in the step: another build may have been waiting for the lock. When cargo itself
# had to wait, another build had it, and what that one left is not told apart from
# cargo's own.
cargo_step() { # nothing|more|any, NAME, COMMAND...
  local rc
  cache nothing
  MAY="$1"
  shift
  step "$@"
  rc=$?
  MAY=nothing
  if [ ! -e "$STEPS/foreign" ] && grep -q '^ *Blocking waiting for file lock on .*directory' "$STEPS/$1.out" 2>/dev/null; then
    echo "another build ran in it when the step $1 began" >"$STEPS/foreign"
  fi
  return "$rc"
}
then_note() { # nothing|more|any, COMMAND...
  local rc may="$1"
  shift
  "$@"
  rc=$?
  [ -n "$told" ] || cache "$may" # (told: see run)
  return "$rc"
}
BUILDING=1
cache any

# ---- stop the run, rather than fill the disk
(
  while sleep 20 && kill -0 $$; do
    if [ "$(free_gb)" -lt "$STOP_FREE_GB" ]; then
      # Again after each sleep: a step may just have been about to start.
      : >"$LOW"
      rm -f "$STEPS/go"
    fi
  done
) >/dev/null 2>&1 &
WATCH=$!
disown "$WATCH" # or bash 3.2 says, after the verdict, that it was killed

FAILED=""
GOOD="" # the steps that ended well; a pass needs all of DUE in it
TEST_RAN="" DOCTEST_RAN="" # the commands of these two steps, as they ran
step() {
  local name="$1" rc out
  shift
  [ -e "$LOW" ] && return
  out="$STEPS/$name.out"
  echo "== $name: $* (until it ends, its output is in $out)" >>"$LOG"
  case "$name" in
    test) TEST_RAN=" $* " ;;
    doctest) DOCTEST_RAN=" $* " ;;
  esac
  # The runner of the script tests gives its files ten seconds and then five.
  case "$1" in
    cargo) run 0 20 then_note "$MAY" "$@" >"$out" 2>&1 ;;
    *) run 0 20 "$@" >"$out" 2>&1 ;;
  esac
  rc=$?
  cat "$out" >>"$LOG"
  : >"$out.logged"
  echo "== $name: exit $rc${LOST:+ ($LOST)}" >>"$LOG"
  if [ "$rc" -eq 0 ]; then
    echo "  ok    $name"
    GOOD="$GOOD $name"
  else
    echo "  FAIL  $name"
    [ -z "$LOST" ] || echo "    its exit code 0 does not count: $LOST"
    FAILED="$FAILED $name"
  fi
  return "$rc"
}

compute_plan

# The script test files, side by side: LF_GATE_SCRIPT_JOBS at once, largest first.
# A runner starts them, each in a process group of its own, waits for each for
# LF_GATE_SCRIPT_S seconds at most, and prints their output in the listed order.
# A file passes only when the shell that ran it wrote down exit code 0.
# However a file ends, its group is ended: TERM, and KILL after ten seconds. A
# signal reaches a whole group, so no process is ever looked up; one that leaves
# the group is its file's to end. The runner has a group of its own too: TERM
# from its guard makes it end the files' groups and then itself, and only then
# is the lock given back. When the gate dies, as by KILL to its group, the
# runner sees that its parent is gone and ends the files at once.
run_script_tests() {
  # clean_tmp removes what a stopped file leaves there, with the lock still held.
  export TMPDIR="$CARGO_TARGET_DIR/tmp"
  mkdir -p "$TMPDIR"
  # A test that builds must not build in the gate's cache.
  unset CARGO_BUILD_BUILD_DIR CARGO_TARGET_DIR
  # exec: the step's first process, which the guard waits for, is the runner.
  exec python3 -I - "$$" "$SCRIPT_S" "$SCRIPT_JOBS" "$STEPS/script-files" "$RECORD" "$@" <<'PYSCRIPTS'
import os, re, signal, subprocess, sys, tempfile, time

os.setpgid(0, 0)
# The gate's id comes from the gate: one killed before this line is not the
# parent any more.
gate, limit, report, record, files = int(sys.argv[1]), int(sys.argv[2]), sys.argv[4], sys.argv[5], sys.argv[6:]
try:
    cpus = len(os.sched_getaffinity(0))
except AttributeError:  # macOS
    cpus = os.cpu_count() or 1
jobs = int(sys.argv[3] or max(2, cpus // 2))
told = []
signal.signal(signal.SIGTERM, lambda *_: told.append(True))
# Ignored by whoever started the gate, it would hide exit codes, here and in
# the files.
signal.signal(signal.SIGCHLD, signal.SIG_DFL)


def say(data):
    data = data if isinstance(data, bytes) else data.encode() + b"\n"
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()


def reached(p, sig):  # sends sig (0: none) to p's group: is there any left?
    p.poll()  # a dead leader that nobody waited for would count
    try:
        os.killpg(p.pid, sig)
        return True
    except OSError:  # none; macOS says EPERM when the last ones are dying
        return False


def stop(procs):
    for sig, wait in (signal.SIGTERM, 10), (signal.SIGKILL, 5):
        procs = [p for p in procs if reached(p, sig)]
        end = time.monotonic() + wait
        while procs and time.monotonic() < end and (sig == signal.SIGKILL or os.getppid() == gate):
            time.sleep(0.02)
            procs = [p for p in procs if reached(p, 0)]


def size(i):
    try:
        return os.path.getsize(files[i])
    except OSError:
        return 0


began = time.monotonic()
todo = sorted(range(len(files)), key=size, reverse=True)
outs = [tempfile.TemporaryFile() for _ in files]
codes = [tempfile.TemporaryFile() for _ in files]  # written by the file's shell
running, start, ended = {}, {}, {}  # by the file's number; ended: how, and after how long
shown = 0
# How a script test says that it left a check out, and unittest: how many tests.
SKIPS = re.compile(r"skip(?:ped|ping)?:? |(?:OK|FAILED) \((?:.*, )?skipped=(\d+)", re.I)
skips = []


def show(last):
    # The files that have ended, up to the first that has not.
    global shown
    while shown < len(files) and (last or shown in ended):
        say("-- " + files[shown])
        outs[shown].seek(0)
        text = outs[shown].read()
        say(text if not text or text.endswith(b"\n") else text + b"\n")
        say("--- %s: %s (%d s)" % (files[shown], *ended.get(shown, ("not run", 0))))
        for line in text.decode(errors="replace").splitlines():
            m = SKIPS.match(line)
            if m:
                skips.append("%s %s: %s\n" % (m[1] or 1, files[shown], line))
        shown += 1


try:
    while len(ended) < len(files) and not told and os.getppid() == gate:
        while todo and len(running) < jobs:
            i = todo.pop(0)
            cmd = ["python3", "-I"] if files[i].endswith(".py") else ["bash"]
            start[i] = time.monotonic()
            running[i] = subprocess.Popen(
                ["bash", "-c", '"$@" >&2; echo "$?"', "gate.sh"] + cmd + [files[i]],
                stdin=subprocess.DEVNULL, stdout=codes[i], stderr=outs[i],
                start_new_session=True)
        time.sleep(0.05)
        over = []
        for i, p in list(running.items()):
            took = time.monotonic() - start[i]
            if p.poll() is not None:
                codes[i].seek(0)
                code = codes[i].read().decode().strip()
                ended[i] = ("exit " + code if code else "no exit code", took)
            elif took >= limit:
                ended[i] = ("stopped: still running after %d s" % limit, took)
            else:
                continue
            over.append(running.pop(i))
        stop(over)
        show(False)
finally:
    # Nothing runs here unless the runner was told to stop, or failed.
    stop(running.values())
    for i in running:
        ended[i] = ("stopped with the gate", time.monotonic() - start[i])
    show(True)
# For the gate, apart from what the files print: how each file ended.
with open(report, "w") as out:
    for i, f in enumerate(files):
        out.write("%s %s\n" % (ended.get(i, ("not run",))[0], f))
with open(report + ".skips", "w") as out:
    out.writelines(skips)
failed = [f for i, f in enumerate(files) if ended.get(i, ("",))[0] != "exit 0"]
say("--- %d files, %d at a time, %d s" % (len(files), jobs, time.monotonic() - began))
if failed:
    say("--- failed: " + " ".join(failed))
code = 1 if failed or told or not files else 0
with open(record, "w") as out:  # as the shell of another step does: see run
    out.write("%d\n" % code)
sys.exit(code)
PYSCRIPTS
}

# What a file of the commit, or the caller's own cargo configuration, can do to
# leave tests out or to hide a failure, without a word from cargo or nextest. A
# setting that could do so unseen is refused; what the workspace leaves out on
# purpose is said, and so are settings that change how the tests are built. The
# two kinds of configuration are read by cargo itself, so that no way of writing
# a key gets past. (`default-members` and the like: the test commands name every
# crate. The environment: see the head of the script.)
check_config() {
  python3 -I - <<'PYCONFIG'
import json, os, re, shutil, subprocess, sys
from pathlib import PurePath

failed = False


def refuse(what):
    global failed
    failed = True
    print("  refused: " + what)


def leave(why):  # what cannot be read is no pass
    refuse(why)
    sys.exit(1)


def out(*cmd, where=".", **env):
    try:
        return subprocess.run(cmd, check=True, stdout=subprocess.PIPE, cwd=where,
                              env=dict(os.environ, **env)).stdout.decode()
    except (OSError, subprocess.CalledProcessError):
        leave("`%s` failed, so what it would show is not known (see the log)" % " ".join(cmd))


def settings(*more, cargo="cargo", where="."):  # `cargo config` is not stable yet
    return json.loads(out(cargo, "-Zunstable-options", *more, "config", "get", "--format", "json",
                          where=where, RUSTC_BOOTSTRAP="1"))


def leaves(value, path=()):  # the path of each setting, without the places in lists
    if isinstance(value, dict) and value:
        for k, v in value.items():
            yield from leaves(v, path + (k,))
    elif isinstance(value, list) and any(isinstance(v, dict) for v in value):
        for v in value:
            yield from leaves(v, path)
    else:
        yield path


version = out("rustc", "--version").strip()
print("  toolchain: " + version)
# The one that the commit names, as rustup keeps it, and each tool from it: a
# directory's override in rustup, or another program of the name on PATH or in
# cargo's home, would check something else, or nothing, whatever version it says.
try:
    with open("rust-toolchain.toml", encoding="utf-8") as text:
        pin = re.search(r"""^\s*channel\s*=\s*["'](\d+\.\d+\.\d+)["']""", text.read(), re.M)
except FileNotFoundError:
    pin = None
if pin and version.split()[1:2] != [pin[1]]:
    refuse("the toolchain is not the %s of rust-toolchain.toml" % pin[1])
sysroot = os.path.realpath(out("rustc", "--print", "sysroot").strip())
BIN = sysroot + "/bin/"
kept = os.path.realpath(os.path.join(os.environ.get("RUSTUP_HOME") or os.environ["HOME"] + "/.rustup", "toolchains"))
if os.path.dirname(sysroot) != kept or pin and not os.path.basename(sysroot).startswith(pin[1] + "-"):
    # The gate does not ask a program on PATH where its rustup keeps the
    # toolchains: the caller says so, with RUSTUP_HOME.
    there, remedy = os.path.dirname(sysroot), ""
    if there != kept and os.path.basename(there) == "toolchains":
        remedy = (": it is a toolchain of another rustup home, %s (the rustc on PATH may set a RUSTUP_HOME of its own);"
                  " run the gate with RUSTUP_HOME=%s" % ((os.path.dirname(there),) * 2))
    refuse("the toolchain %s is not rustup's own%s in %s%s" % (sysroot, " " + pin[1] if pin else "", kept, remedy))
# Where cargo looks for a subcommand: see own_tools.
dirs = os.environ["PATH"].split(os.pathsep)
home = PurePath(os.path.abspath(os.environ.get("CARGO_HOME") or os.environ["HOME"] + "/.cargo")) / "bin"
if home not in map(PurePath, dirs):
    dirs.insert(0, str(home))
for tool in ("cargo", "rustc", "rustdoc", "rustfmt", "cargo-fmt", "cargo-clippy", "clippy-driver"):
    found = shutil.which(tool, path=os.pathsep.join(dirs))
    if not found or os.path.realpath(found) != BIN + tool:
        refuse("`%s` is not that of the toolchain: it is %s, not %s" % (tool, found, BIN + tool))

# ---- cargo's configuration files: the commit's, the user's, and any between
QUIET = {"net", "http", "registry", "registries", "source", "credential-alias", "term",
         "cargo-new", "future-incompat-report", "cache", "install", "doc", "alias"}
conf = settings()
for path in sorted(set(leaves(conf))):
    name = "cargo's configuration sets " + ".".join(path)
    if path[:1] == ("alias",) and path[1:2] in (("nextest",), ("clippy",), ("fmt",)):
        refuse(name + ": the gate's own command would be another")
    elif path[:1] == ("term",) and "_".join(("CARGO",) + path).upper().replace("-", "_") not in os.environ:
        refuse(name + ": the gate has no value of its own for it, and reads what cargo prints")
    elif path[:2] == ("build", "target") or "runner" in path[1:]:
        refuse(name + ": the tests would not run, or not as built for this machine")
    elif path and path[0] not in QUIET and path[-1] not in ("linker", "ar") and path[:2] not in (
            ("build", "jobs"), ("build", "target-dir"), ("build", "build-dir"), ("build", "incremental")):
        print("  note: " + name)

# ---- those of them that are not the commit's: what lies above the worktree and
# in cargo's home. Only what is known to turn no failure into a pass is let
# through, and named in the verdict when it changes what is built or run.
CALM = (QUIET - {"source"}) | {"resolver"}
BUILD_ONLY = {"opt-level", "debug", "split-debuginfo", "strip", "codegen-units", "lto", "incremental"}
BUILD_VARS = re.compile(r"(HOST_|TARGET_)?(CC|CXX|AR|LD|RANLIB|CFLAGS|CXXFLAGS|CPPFLAGS|LDFLAGS)(_\w+)?"
                        r"|MACOSX_DEPLOYMENT_TARGET|SDKROOT|DEVELOPER_DIR|PKG_CONFIG\w*|(OPENSSL|ZSTD|SQLITE3?|LIBCLANG)_\w+")
LINK_FLAG = re.compile(r"(-C|--codegen[ =]) *(link-args?|linker|target-cpu)=.*")


def link_only(flags):
    flags = " ".join(flags) if isinstance(flags, list) else str(flags)
    return all(LINK_FLAG.fullmatch(f.strip()) for f in re.split(r" +(?=-C|--)", flags.strip()) if f)


def values(value, path=()):
    if isinstance(value, dict):
        for k, v in value.items():
            yield from values(v, path + (k,))
    else:
        yield path, value


named = set()
for path, value in values(settings(cargo=BIN + "cargo", where=os.path.dirname(os.path.realpath(".")))):
    if path[0] in CALM or path[:1] == ("target",) and path[-1] in ("linker", "ar") or path[:2] in (
            ("build", "jobs"), ("build", "target-dir"), ("build", "build-dir"), ("build", "incremental"),
            ("build", "rustc-wrapper"), ("build", "rustc-workspace-wrapper")):  # the last four: the gate sets its own
        continue
    if (path[0] == "source" or path[0] == "profile" and path[-1] in BUILD_ONLY
            or path[0] in ("build", "target") and path[-1] == "rustflags" and link_only(value)
            or path[0] == "env" and BUILD_VARS.fullmatch(path[1])):
        named.add(".".join(path))
    else:
        refuse("cargo's configuration outside the commit sets %s: it could turn a failure into a pass" % ".".join(path))
if named:
    print("  for the verdict: cargo's configuration outside the commit sets " + ", ".join(sorted(named)))

# ---- git's: attributes that no commit holds, and that take files out of a search
extra = out("git", "rev-parse", "--git-path", "info/attributes").rstrip("\n")
try:
    with open(extra, errors="replace") as text:
        if any(l.strip() and not l.lstrip().startswith("#") for l in text):
            refuse("%s has attributes of its own: a search could leave files out" % extra)
except FileNotFoundError:
    pass

# ---- nextest's: only settings known to leave every test in the run, and its
# failure a failure. Any other is refused: say it here first.
SLOW = {("slow-timeout",), ("slow-timeout", "period"), ("slow-timeout", "terminate-after"),
        ("slow-timeout", "grace-period")}
TESTS = SLOW | {("threads-required",)}
KNOWN = TESTS | {("fail-fast",), ("test-threads",)} | {
    ("overrides",) + k for k in TESTS | {("filter",), ("platform",), ("test-group",), ("priority",)}}
FILE = ".config/nextest.toml"
if os.path.lexists(FILE):
    # Read as if it were cargo's, and so together with that. The tables that
    # only cargo knows mean nothing to nextest.
    both = settings("--config", FILE)
    for k in QUIET | {"build", "env", "host", "target", "unstable", "patch", "paths", "resolver"}:
        both.pop(k, None)
    for path in sorted(set(leaves(both))):
        if path[:1] == ("test-groups",) and path[2:] == ("max-threads",):
            continue
        if path[:1] == ("profile",) and (path[1:2] != ("default",) or path[2:] in KNOWN):
            continue  # another profile is not the one that the gate runs
        refuse("%s sets %s: not known to leave every test in the run (check_config in scripts/gate.sh)"
               % (FILE, ".".join(path)))

# ---- what the manifests leave out
meta = json.loads(out("cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"))
here = os.path.realpath(".")
if os.path.realpath(meta["workspace_root"]) != here:
    refuse("the workspace is that of %s, not of the commit" % meta["workspace_root"])


def rel(path):
    return os.path.relpath(os.path.realpath(path), here)


members, sources = {"Cargo.toml"}, set()
for p in sorted(meta["packages"], key=lambda p: p["name"]):
    members.add(rel(p["manifest_path"]))
    for t in p["targets"]:
        src, kinds = rel(t["src_path"]), set(t["kind"])
        sources.add(src)
        if kinds & {"example", "bench", "custom-build"}:
            continue
        if not t["test"]:
            print("  not run: %s: test = false in %s" % (src, p["name"]))
        if t.get("required-features"):
            print("  not run without the features %s: %s" % (", ".join(t["required-features"]), src))
        if kinds & {"lib", "rlib", "proc-macro"} and not t["doctest"]:
            print("  not run: the doctests of %s: doctest = false" % src)
PROGRAM = re.compile(r"(tests/[^/]+|tests/[^/]+/main|src/(lib|main)|src/bin/[^/]+|src/bin/[^/]+/main)\.rs")
CHOICE = re.compile(r"""(^|[\s{,."'])(harness|debug-assertions)["']?\s*=|\\[uU]""")
crates = {os.path.dirname(m) for m in members}
for f in sorted(filter(None, out("git", "ls-files", "-z").split("\0"))):
    if os.path.basename(f) == "Cargo.toml":
        if f not in members:
            print("  not run: %s is no member of the workspace" % f)
        else:
            with open(f, encoding="utf-8") as text:
                for line in text:
                    if not line.lstrip().startswith("#") and CHOICE.search(line):
                        print("  may change which tests run or count: %s: %s" % (f, line.strip()))
    elif f not in sources and any(
            f.startswith(c + "/" if c else "") and PROGRAM.fullmatch(f[len(c) + 1 if c else 0:]) for c in crates):
        print("  not run: %s is no program of its crate" % f)

# ---- what looks like a test and is none that the gate runs
LOOKS = re.compile(r"(test|tests?[-_.].*|.*[-_]test)\.(sh|bash|zsh|py)")
RUNS = re.compile(r"(eval|ops|scripts)/(.*/)?(test_[^/]*\.py|test-[^/]*\.sh|[^/]*-test\.sh)")
for f in sorted(filter(None, out("git", "ls-files", "-z").split("\0"))):
    if not LOOKS.fullmatch(os.path.basename(f)):
        continue
    if not RUNS.fullmatch(f):
        refuse("%s looks like a test and is not run: only test_*.py, test-*.sh and *-test.sh under eval/, ops/ and "
               "scripts/ are" % f)
    elif f.endswith(".py") and os.path.isfile(f):
        with open(f, encoding="utf-8", errors="replace") as text:
            text = text.read()
        if re.search(r"^\s*(async\s+)?def test|\bTestCase\b", text, re.M) and not re.search(
                r"^if __name__ == |^unittest\.main\(", text, re.M):
            refuse("%s has tests and does not run them when it is started: it needs unittest.main()" % f)

# ---- what lies outside the commit
def outside(path):
    return os.path.commonpath([os.path.realpath(path), here]) != here


for line in filter(None, out("git", "ls-files", "-s", "-z").split("\0")):
    mode, f = line.split(" ", 1)[0], line.split("\t", 1)[1]
    if mode == "120000" and outside(f):
        refuse("%s is a link to %s, outside the commit" % (f, os.readlink(f)))
for p in meta["packages"]:
    for d in p["dependencies"]:
        if d.get("path") and outside(d["path"]):
            refuse("%s takes %s from %s, outside the commit" % (p["name"], d["name"], d["path"]))
with open("Cargo.toml", encoding="utf-8") as text:
    replaced = re.search(r"\b(patch|replace)\b", text.read())
if replaced:  # what stands in for a dependency is only in the whole list
    for p in json.loads(out("cargo", "metadata", "--locked", "--format-version", "1"))["packages"]:
        if p["source"] is None and outside(p["manifest_path"]):
            refuse("%s is that of %s, outside the commit" % (p["name"], p["manifest_path"]))

# ---- what the caller tells the tests themselves
told = [v for v in sorted(os.environ) if v.startswith("LANTERNFISH_") and v[12:] not in (
    "DATA", "MIN_FREE_GB", "GIT", "RG", "GREP")]
if told:
    print("  note: the caller sets, for the tests, " + ", ".join(told))
sys.exit(1 if failed else 0)
PYCONFIG
}

step config check_config
grep '^  ' "$STEPS/config.out" 2>/dev/null
SAY_MORE="$(sed -n 's/^  for the verdict: //p' "$STEPS/config.out" 2>/dev/null)"
if [ -n "$SAY_MORE" ]; then
  TIER="$TIER; $SAY_MORE"
  CHOSEN="$CHOSEN $SAY_MORE"
fi

CLIPPY_OK=1
if [ "$LINT" = 1 ] || [ "$LINT" = fmt ]; then
  cargo_step nothing fmt cargo fmt --all --check
fi
if [ "$LINT" = 1 ]; then
  cargo_step any clippy cargo clippy --workspace --locked --all-targets -- -D warnings || CLIPPY_OK=0
fi
if [ -n "$TEST_ARGS" ]; then
  # Whatever the commit's configuration says: of a test that passed nothing is
  # shown, and of one that failed before the Summary; no test is left out, and
  # one that failed once has failed. The user's configuration is not read. What a
  # test that passed said is in nextest's report, for the tests that skip themselves.
  SAY="--success-output never --failure-output immediate $NEXTEST_ALL --retries 0"
  if ! python3 -I -c 'import json, sys
print("[profile.default.junit]\npath = %s\nstore-success-output = true" % json.dumps(sys.argv[1]))' "$STEPS/junit.xml" >"$STEPS/nextest.toml"; then
    echo "gate: $STEPS/nextest.toml could not be written" >&2
  fi
  # Built first and by itself, so that from here on nothing in the build cache has
  # a reason to change. (nextest builds with this very command.)
  # shellcheck disable=SC2086
  [ "$CLIPPY_OK" -ne 1 ] || cargo_step any build cargo test --no-run $TEST_ARGS --locked
  if [ "$CLIPPY_OK" -eq 1 ] && [ "$RUNNER" = nextest ]; then
    # shellcheck disable=SC2086
    if [ -n "$SLOW_FILTER" ]; then
      cargo_step nothing test cargo nextest run $TEST_ARGS $SAY --tool-config-file "gate:$STEPS/nextest.toml" --locked --no-fail-fast --no-tests=pass -E "not ($SLOW_FILTER)"
    else
      cargo_step nothing test cargo nextest run $TEST_ARGS $SAY --tool-config-file "gate:$STEPS/nextest.toml" --locked --no-fail-fast --no-tests=pass
    fi
    # nextest does not run doctests.
    # shellcheck disable=SC2086
    cargo_step more doctest cargo test --doc $TEST_ARGS --locked --no-fail-fast
  elif [ "$CLIPPY_OK" -eq 1 ]; then
    # shellcheck disable=SC2086
    # (more: this one builds what the doctests need, as it runs them too.)
    cargo_step more test cargo test $TEST_ARGS --locked --no-fail-fast
  else
    echo "  skip  test (clippy failed)"
  fi
fi
if [ -n "$SCRIPT_TESTS" ]; then
  # shellcheck disable=SC2086
  step script-tests run_script_tests $SCRIPT_TESTS
  # The runner's report: each planned file, once, with exit 0, and no other.
  # shellcheck disable=SC2086
  if [ "$(LC_ALL=C sort "$STEPS/script-files" 2>/dev/null)" = "$(printf 'exit 0 %s\n' $SCRIPT_TESTS | LC_ALL=C sort -u)" ]; then
    GOOD="$GOOD script-count"
  fi
fi
# The tests the slow set left out, counted for the count line and the
# verdict (R32). A listing, after the run, of what was built for it; not a
# step, so it changes no verdict. Without a nextest summary in the output of
# the test step the binaries may not be built, and the listing is not tried.
# It runs as a step does, and is stopped after LIST_S seconds.
DEFERRED=""
if [ -n "$SLOW_SAY" ] && [ -n "$SLOW_FILTER" ] && [ -n "$TEST_ARGS" ] &&
  [ "$RUNNER" = nextest ] && [ "$CLIPPY_OK" -eq 1 ]; then
  DEFERRED="tests not counted"
  if [ ! -e "$LOW" ] && grep -q -E '^ +Summary \[' "$STEPS/test.out"; then
    echo "== deferred: cargo nextest list $TEST_ARGS -E $SLOW_FILTER" >>"$LOG"
    # shellcheck disable=SC2086
    run "$LIST_S" 10 cargo nextest list $TEST_ARGS $NEXTEST_ALL --locked --message-format oneline -E "$SLOW_FILTER" >"$STEPS/deferred" 2>>"$LOG"
    lrc=$?
    [ "$lrc" -eq 0 ] || echo "== deferred: exit $lrc (stopped after $LIST_S s, or failed)" >>"$LOG"
    if [ -e "$STEPS/late" ]; then
      echo "== deferred: listing timed out after $LIST_S s" >>"$LOG"
    elif [ "$lrc" -eq 0 ] && [ -f "$STEPS/deferred" ]; then
      DEFERRED="$(grep -c . "$STEPS/deferred") tests"
      [ "$DEFERRED" = "1 tests" ] && DEFERRED="1 test"
      pre="${TIER%%"($SLOW_SAY)"*}"
      post="${TIER#*"($SLOW_SAY)"}"
      TIER="$pre($SLOW_SAY, $DEFERRED)$post"
    fi
  fi
fi
# Without the user's and the system's attributes: `binary` there would take
# files out of the search.
step paths env GIT_ATTR_NOSYSTEM=1 GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.attributesFile \
  GIT_CONFIG_VALUE_0=/dev/null bash scripts/check-no-local-paths.sh
step licences python3 -I scripts/third-party-licenses.py --check

# Reads the output of the two test steps alone, each from its own file. What
# another step prints cannot get there. Of what is in them, a program's own
# last word counts: nextest's Summary and cargo's `test result:` of each test
# program come after all that its tests print. When nextest never prints its
# summary, its last progress counter still tells us how many tests finished.
#
# A test that ends its program, as by exit(0), takes the tests after it along, and
# cargo sees a program that ended well. So under cargo test, and for the doctests,
# each program must say of as many tests how they ended as it said it would run.
# Under nextest each test is a program of its own; the report must have as many
# tests as the Summary says ran, and the Summary as many as were to start, and one
# that passed must have come to the end of its program.
#
# The tests that passed because they left themselves out, for want of a tool or a
# variable, are found by what they say, and go to $STEPS/skipped, a line for each,
# with those of the script tests.
#
# Succeeds when the test step says how many tests it ran, that is not none, no test
# or doctest failed, whatever the exit code of its step, and all of the above holds.
count_tests() {
  python3 -I - "$RUNNER" "$STEPS" "$SLOW_SAY" "$DEFERRED" <<'PYCOUNTS'
import re, sys
import xml.etree.ElementTree as xml

passed = failed = skipped = 0
completed = 0
ran = 0  # by the test step, without the doctests
scheduled = None
nextest = sys.argv[1] == "nextest"
summary = None
cargo_result = False
wrong = []  # why the numbers prove nothing


def lines(name):
    try:
        with open(sys.argv[2] + "/" + name + ".out", errors="replace") as f:
            yield from f
    except FileNotFoundError:  # the step was left out
        pass


def cargo(name):  # the numbers of each run of tests of each program
    runs = []  # [program, tests it was to run, the numbers of its last result line]
    for line in lines(name):
        if m := re.match(r" +(?:Running|Doc-tests) (.*)", line):
            runs.append([m[1].strip(), None, None])
        elif runs and (m := re.match(r"running (\d+) tests?$", line)):
            if runs[-1][1] is not None:  # the doctests of a crate can be two runs
                runs.append([runs[-1][0], None, None])
            runs[-1][1:] = int(m[1]), None
        elif runs and (m := re.match(r"test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured", line)):
            runs[-1][2] = [int(n) for n in m.groups()]
    for program, wanted, result in runs:
        if wanted is None or result is None or sum(result) != wanted:
            wrong.append("%s ended before its last test, or does not say what it ran" % program)
    return [r[2][:3] for r in runs if r[2]]


# How the tests of this repository say that they left themselves out.
SKIP = re.compile(r"\s*(skip|skipped|skipping) ?:|.*: .*\bskipped$|.*; skipping$|.* is not run:|.*\bNOT CHECKED\b", re.I)
left_out = []


def report():  # of nextest: the number of tests in it
    count = 0
    for suite in xml.parse(sys.argv[2] + "/junit.xml").getroot().iter("testsuite"):
        for case in suite.iter("testcase"):
            count += 1
            if case.find("failure") is not None or case.find("error") is not None:
                continue
            name = "%s %s" % (suite.get("name"), case.get("name"))
            out, err = ((case.findtext(k) or "").splitlines() for k in ("system-out", "system-err"))
            if not any(l.startswith("test result: ok. 1 passed; ") for l in out):
                wrong.append("%s passed, but its program ended before the test did" % name)
            said = [l.strip() for l in out + err if SKIP.match(l)]
            if said:
                left_out.append("%s: %s" % (name, said[0]))
    return count


for name in ("doctest",) if nextest else ("test", "doctest"):
    for p, f, i in cargo(name):
        cargo_result = True
        passed += p
        failed += f
        skipped += i
        if name == "test":
            ran += p + f
for line in lines("test") if nextest else ():
    if re.match(r"^ +Summary \[", line):
        summary = line
    elif m := re.match(r"^ +Starting (\d+) tests? across ", line):
        scheduled = int(m[1])
    elif m := re.match(r"^ +[A-Z][A-Z0-9 +_-]* +\[[^\]]+\] +\( *(\d+)/(\d+)\) ", line):
        completed = max(completed, int(m[1]))
        scheduled = int(m[2])
for n, word in re.findall(r"(\d+) (passed|failed|timed out|exec failed|skipped)", summary or ""):
    if word == "passed":
        passed += int(n)
        ran += int(n)
    elif word == "skipped":
        skipped += int(n)
    else:
        failed += int(n)
if summary and ran:
    whole = re.match(r" +Summary \[[^\]]*\] +(\d+) tests? run: ", summary)
    try:
        reported = report()
    except (OSError, xml.ParseError) as e:
        wrong.append("nextest's report cannot be read: %s" % e)
    else:
        if not whole or not int(whole[1]) == scheduled == reported:
            wrong.append("nextest was to run %s tests, says %s, and reports %d"
                         % (scheduled, whole[1] if whole else "that it stopped early", reported))
with open(sys.argv[2] + "/skipped", "w") as f:
    f.writelines(l + "\n" for l in left_out)

for w in wrong[:20]:
    print("  no proof: " + w)
if nextest and not summary:
    progress = f"{completed} of {scheduled} tests finished" if scheduled is not None else "test count unknown"
    say = f"  tests: nextest stopped before its summary ({progress})"
    if cargo_result:
        say += f"; doctests: {passed} passed, {failed} failed, {skipped} ignored"
elif summary or cargo_result:
    say = f"  tests: {passed} passed, {failed} failed, {skipped} ignored or left out"
else:
    sys.exit(1)
# What the slow set left to the full gate, when it left anything (R32).
# nextest leaves a program out whole, and does not count its tests among
# the skipped ones, so they are said apart.
programs, tests = sys.argv[3], sys.argv[4]
if programs and tests and tests != "tests not counted":
    say += "; deferred to the full gate and not counted here: %s (%s)" % (tests, programs)
elif programs:
    say += "; deferred to the full gate and not counted here: %s (tests not counted)" % programs
print(say)
sys.exit(0 if ran and not failed and not wrong and (summary or not nextest) else 1)
PYCOUNTS
}
COUNTS="$(count_tests)" && GOOD="$GOOD test-count"

# What passed and checked nothing, or not all: said above the verdict, each by its
# name, and counted in it.
SKIPPED=""
if [ -s "$STEPS/skipped" ] || [ -s "$STEPS/script-files.skips" ]; then
  n="$(cat "$STEPS/skipped" 2>/dev/null | grep -c .)"
  m="$(awk '{ n += $1 } END { print n + 0 }' "$STEPS/script-files.skips" 2>/dev/null)"
  SKIPPED="skipped themselves: ${n:-0} tests, ${m:-0} checks of the script tests"
  TIER="$TIER; $SKIPPED"
  PROOF_ALLOWED="$SKIPPED"
  { echo "== $SKIPPED" && cat "$STEPS/skipped" "$STEPS/script-files.skips"; } >>"$LOG" 2>/dev/null
fi

# Every planned crate is in the commands that ran, and nothing was filtered out
# but what the plan defers.
crates_ran() {
  local filter=""
  [ -z "$SLOW_FILTER" ] || filter="-E not ($SLOW_FILTER) "
  case "$RUNNER" in
    nextest)
      [ "$TEST_RAN" = " cargo nextest run $TEST_ARGS $SAY --tool-config-file gate:$STEPS/nextest.toml --locked --no-fail-fast --no-tests=pass $filter" ] &&
        [ "$DOCTEST_RAN" = " cargo test --doc $TEST_ARGS --locked --no-fail-fast " ]
      ;;
    *) [ "$TEST_RAN" = " cargo test $TEST_ARGS --locked --no-fail-fast " ] ;;
  esac
}
crates_ran && GOOD="$GOOD test-crates"

# The last thing before the verdict: what the steps saw was the commit, and what
# they ran was built from it.
if prove_tree end >"$STEPS/tree.out" 2>&1; then
  GOOD="$GOOD tree"
  cache done && GOOD="$GOOD cache"
elif distrust_tree; [ ! -e "$LOW" ]; then
  FAILED="$FAILED tree"
  TIER="$TIER; not the commit's: $(cat "$STEPS/tree.wrong" 2>/dev/null || echo "not known, it could not be compared")"
  echo "  FAIL  tree"
  grep '^  ' "$STEPS/tree.out"
fi
BUILDING=""
if [ -e "$STEPS/foreign" ] && [ ! -e "$LOW" ]; then
  FAILED="$FAILED cache"
  TIER="$TIER; the build cache is not known to be the gate's own: $(cat "$STEPS/foreign")"
  echo "  FAIL  cache"
fi
{ echo "== tree:" && cat "$STEPS/tree.out"; } >>"$LOG"

MISSING=""
for s in $DUE; do
  case " $GOOD " in *" $s "*) ;; *) MISSING="$MISSING $s" ;; esac
done

if [ -e "$LOW" ]; then
  rm -f "$LOW"
  VERDICT="GATE BLOCKED $SHORT: disk: fell below $STOP_FREE_GB GB free during the run; stopped."
  RC=74
elif [ -n "$FAILED" ]; then
  VERDICT="GATE FAIL $SHORT:$FAILED [$TIER]"
  RC=1
elif [ -n "$MISSING" ]; then
  VERDICT="GATE FAIL $SHORT: no good outcome on record for$MISSING [$TIER]"
  RC=1
else
  RC=0
  PASS_STALE=0
  if [ "$STALE_OK" -eq 1 ] && is_stale; then PASS_STALE=1; fi
  NOW_TIP="$(base_now || true)"
  if [ -n "$NOW_TIP" ] && [ "$NOW_TIP" != "$BASE_TIP" ] &&
    ! git merge-base --is-ancestor "$NOW_TIP" "$SHA" &&
    ! git merge-base --is-ancestor "$SHA" "$NOW_TIP"; then
    TIER="$TIER; $BASE_BRANCH moved to $(git rev-parse --short "$NOW_TIP") during the run: merge $BASE_BRANCH and gate again"
  fi
  # Which tests read what the change touches is known only as far as READERS says.
  case "$TIER" in full:*) ;; *) TIER="$TIER; no other test ran" ;; esac
  VERDICT="GATE PASS $SHORT [$TIER]"
fi

# A verdict that is not stored whole is no pass. What a later run relies on
# comes after it.
VERDICT="$VERDICT ($(date '+%Y-%m-%d %H:%M'), log $LOG)"
if ! { printf '%s\n' "$VERDICT" >"$GATE_DIR/verdict.$$"; } 2>/dev/null ||
  [ "$(cat "$GATE_DIR/verdict.$$" 2>/dev/null)" != "$VERDICT" ] ||
  ! mv "$GATE_DIR/verdict.$$" "$GATE_DIR/results/$SHA" ||
  [ ! -f "$GATE_DIR/results/$SHA" ]; then
  if [ "$RC" -eq 0 ]; then
    RC=74
    VERDICT="GATE BLOCKED $SHORT: disk: every step passed, but the verdict could not be stored in $GATE_DIR/results; this is no pass. (log $LOG)"
  else
    echo "gate: the verdict could not be stored in $GATE_DIR/results" >&2
  fi
fi
if [ "$RC" -eq 0 ] && [ -z "$CHOSEN" ] && { [ -z "$OWN_GATE" ] || [ "$OWN_GATE" = "$SELF_ID" ]; }; then
  if [ -z "$RECHECK_OF" ] && [ "$PASS_STALE" -eq 0 ]; then
    printf 'tree=%s\ngate=%s\nbase=%s\nbase_tip=%s\nlint=%s\ntests=%s\nscripts=%s\nslow=%s\nallowed=%s\nend=1\n' \
      "$SHA" "$OWN_GATE" "$BASE_BRANCH" "$BASE_TIP" "$PROOF_LINT" "$PROOF_TESTS" "$PROOF_SCRIPTS" "$PROOF_SLOW" "$PROOF_ALLOWED" \
      >"$GATE_DIR/proof/$SHA.$$" && mv "$GATE_DIR/proof/$SHA.$$" "$GATE_DIR/proof/$SHA"
  fi
  # The daily full gate bounds what scoped gates can miss on today's tree.
  # A full pass of an old commit, of a stale one, or against another base
  # says nothing about that tree and does not count.
  case "$TIER" in
    full:*)
      if [ "$BASE_BRANCH" = main ] && [ "$PASS_STALE" -eq 0 ] &&
        git merge-base --is-ancestor "$BASE_TIP" "$SHA"; then
        printf '%s %s, %s\nrepository=%s\n' "$(date +%s)" "$SHORT" "$(date '+%Y-%m-%d %H:%M')" "$REPO" >"$GATE_DIR/last-full"
      fi
      ;;
  esac
fi

[ -z "$COUNTS" ] || printf '%s\n' "$COUNTS"
[ -z "$SKIPPED" ] || {
  echo "  passed, but skipped themselves or a part:"
  cat "$STEPS/skipped" 2>/dev/null | sed 's/^/    /'
  sed 's/^[0-9]* /    /' "$STEPS/script-files.skips" 2>/dev/null
}
cat "$STEPS/test.out" "$STEPS/doctest.out" 2>/dev/null |
  grep -E '^test .* FAILED$|^ +(FAIL|TIMEOUT|SIGABRT|SIGSEGV) \[' | sort -u | head -20 | sed 's/^ */  /'
echo "$VERDICT"
# The cache's size, for --status, measured after this run and apart from
# it: du takes minutes. Its output goes nowhere a caller could wait on.
(
  sz="$(du -sh "$GATE_DIR/target" 2>/dev/null | cut -f1 | tr -d ' ')"
  [ -n "$sz" ] && echo "$sz, measured $(date '+%Y-%m-%d %H:%M')" >"$GATE_DIR/cache-size.$$" &&
    mv "$GATE_DIR/cache-size.$$" "$GATE_DIR/cache-size"
) </dev/null >/dev/null 2>&1 &
disown 2>/dev/null || true
exit "$RC"
}
