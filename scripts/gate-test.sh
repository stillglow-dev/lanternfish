#!/usr/bin/env bash
# Tests of scripts/gate.sh that need no build: the stale-commit check (D65).
# It runs the script against a throwaway repository and gate directory.
# Started with TERM ignored (in the background of a shell that ignores
# it, under nohup, by a CI runner), this test and every gate it starts
# would inherit the ignore, which a shell cannot undo, and the TERM the
# test sends (and the gate's own, to a command past its limit) would do
# nothing: the test runs again with INT, TERM, HUP and QUIT at their
# defaults, and SIGPIPE and SIGXFSZ, which python ignores (the list of
# DFL in ops/install/install-test.sh).
if [ -z "${LF_TEST_TERM_DFL:-}" ]; then
  # The caller's settings of the gate do not count here: as if there were one of
  # each, and all wrong. The test sets what it needs itself.
  for v in $(sed -n 's/^#   \(LF_GATE_[A-Z_]*\) .*/\1/p' "$(dirname "$0")/gate.sh"); do export "$v=0"; done
  # Apple's python3 gives such to all that it starts, as to this test below.
  export CPATH=/nowhere LIBRARY_PATH=/nowhere
  LF_TEST_TERM_DFL=1 exec python3 -I -c 'import os, signal, sys
for s in ("SIGINT", "SIGTERM", "SIGHUP", "SIGQUIT", "SIGPIPE", "SIGXFSZ"):
    signal.signal(getattr(signal, s), signal.SIG_DFL)
os.execvp(sys.argv[1], sys.argv[1:])' bash "$0" "$@"
fi
# What a gate it starts sees of SIGPIPE is what a real gate sees: a writer
# to a closed pipe dies of it (141).
bash -c 'yes | head -n 1 >/dev/null; [ "${PIPESTATUS[0]}" = 141 ]' 2>/dev/null ||
  { echo "${0##*/}: SIGPIPE is ignored, so would be every gate this test starts" >&2; exit 1; }
set -uo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
for v in $(compgen -e); do case "$v" in LF_GATE_*) unset "$v" ;; esac; done

# Under a git hook GIT_DIR is set, and this test would make its commits in
# the caller's repository.
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars 2>/dev/null)

GATE="$(cd "$(dirname "$0")" && pwd)/gate.sh"
# Nor what the gate names in its verdict for the build of the crates in C.
eval "$(sed -n '/^builds_with() {/,/^}$/p' "$GATE")"
for v in $(compgen -e); do ! builds_with "$v" || unset "$v"; done
TMP="$(mktemp -d)" || exit 1
[ -d "$TMP" ] || exit 1
# Stopped, it ends its own runs and waits for them first: they write there. A
# second signal does not cut that short.
trap 'trap "" INT TERM HUP; kill $(jobs -p) 2>/dev/null || :; wait; rm -rf "$TMP"' EXIT
trap 'trap "" INT TERM HUP; exit 143' INT TERM HUP
FAILS=0

check() { # name, wanted exit, got exit, output, pattern the output must hold
  if [ "$2" != "$3" ] || ! grep -q -- "$5" <<<"$4"; then
    echo "FAIL $1: exit $3 (wanted $2), output:"
    printf '%s\n' "$4" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  else
    echo "ok   $1"
  fi
}

# The gate of this test must not inherit the state of the gate running it.
unset CARGO_TARGET_DIR
# Named in the verdict when set, which is compared here.
unset LANTERNFISH_GIT LANTERNFISH_RG LANTERNFISH_GREP LANTERNFISH_ZOEKT_BIN LANTERNFISH_ZOEKT_RE2_BIN \
  LANTERNFISH_REQUIRE_ZOEKT LANTERNFISH_REQUIRE_ZOEKT_RE2
export LF_GATE_DIR="$TMP/gate" LF_GATE_MIN_FREE_GB=0 LF_GATE_STOP_FREE_GB=0 LF_GATE_WAIT_MIN=0
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid
export GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid

git init -q -b main "$TMP/repo"
cd "$TMP/repo" || exit 1
commit() { echo "$1" >"$1.md" && git add "$1.md" && git commit -q -m "$1"; }
commit one
# A full gate that finds no script test file fails.
mkdir scripts && echo 'exit 0' >scripts/a-test.sh
git add . && git commit -q -m scripts
git checkout -q -b lane
commit lane
LANE="$(git rev-parse HEAD)"
git checkout -q main
commit two

# The lane lacks main's second commit. Real runs are captured through a
# file: the gate's disk watcher leaves a sleep behind that would hold a
# pipe open for 20 seconds.
bash "$GATE" "$LANE" >"$TMP/out" 2>&1
rc=$?
out="$(cat "$TMP/out")"
check "a commit without main's tip is stale" 76 "$rc" "$out" "^GATE STALE .* main has moved to "
if [ -d "$LF_GATE_DIR/lock" ]; then
  echo "FAIL the stale run left the lock behind"
  FAILS=$((FAILS + 1))
fi
if [ -e "$LF_GATE_DIR/wt" ]; then
  echo "FAIL the stale run checked the commit out"
  FAILS=$((FAILS + 1))
fi
if [ -n "$(ls "$LF_GATE_DIR/results")" ]; then
  echo "FAIL the stale run recorded a verdict"
  FAILS=$((FAILS + 1))
fi

out="$(bash "$GATE" --plan "$LANE" 2>&1)"
check "--plan of a stale commit still answers" 0 $? "$out" "^gate: "

# An option counts after the commit too, and what is no option is refused.
out="$(bash "$GATE" "$LANE" --plan 2>&1)"
check "--plan after the commit makes a plan" 0 $? "$out" "^gate: "
out="$(bash "$GATE" "$LANE" --plan --full 2>&1)"
check "... and --full after both a full one" 0 $? "$out" "^gate: full: --full was given"
mkdir -p "$LF_GATE_DIR/target" && : >"$LF_GATE_DIR/target/kept"
refused() { # the reason, the gate's arguments
  out="$(bash "$GATE" "${@:2}" 2>&1)"
  check "refused, with the usage: ${*:2}" 2 $? "$out" "^gate: $1"
  grep -q 'gate.sh --plan' <<<"$out" || { echo "FAIL ... no usage"; FAILS=$((FAILS + 1)); }
}
refused "no such option here: --ful" HEAD --ful
refused "no such option here: --status" HEAD --status
refused "no such option here: --clean" --full --clean
refused "one commit at a time: HEAD, main" HEAD main
refused "--clean takes nothing else: --plan" --clean --plan
refused "--status takes nothing else: HEAD" --status HEAD
if [ -e "$LF_GATE_DIR/target/kept" ] && [ ! -e "$LF_GATE_DIR/lock" ] && [ ! -e "$LF_GATE_DIR/wt" ]; then
  echo "ok   none of these ran a gate, or deleted the build cache"
else
  echo "FAIL one of these ran a gate, or deleted the build cache"
  FAILS=$((FAILS + 1))
fi
# The server tests' cached fixtures are read-only directories.
mkdir -p "$LF_GATE_DIR/target/tmp/cached/ro/sub"
: >"$LF_GATE_DIR/target/tmp/cached/ro/sub/f"
chmod -R a-w "$LF_GATE_DIR/target/tmp/cached/ro"
out="$(bash "$GATE" --clean 2>&1)"
check "--clean deletes the build cache" 0 $? "$out" "^gate: build cache deleted"
if [ -e "$LF_GATE_DIR/target" ]; then
  echo "FAIL ... read-only directories stay"
  FAILS=$((FAILS + 1))
  chmod -R u+w "$LF_GATE_DIR/target"
fi

# The runs below get past the check and then fail, quickly, because the
# throwaway repository has no workspace to build. Only "not stale" is tested.
bash "$GATE" --stale-ok "$LANE" >"$TMP/out" 2>&1
rc=$?
out="$(cat "$TMP/out")"
check "--stale-ok gates it as it is" 1 "$rc" "$out" "^GATE FAIL "

bash "$GATE" "$LANE" --stale-ok >"$TMP/out" 2>&1
rc=$?
out="$(cat "$TMP/out")"
check "... also after the commit" 1 "$rc" "$out" "^GATE FAIL "

bash "$GATE" main --full >"$TMP/out" 2>&1
rc=$?
out="$(cat "$TMP/out")"
check "main's own tip is not stale, and --full after the commit counts" 1 "$rc" "$out" "^GATE FAIL .*\[full: --full was given"

bash "$GATE" --full main~1 >"$TMP/out" 2>&1
rc=$?
out="$(cat "$TMP/out")"
check "an older commit on main is not stale" 1 "$rc" "$out" "^GATE FAIL "

git checkout -q lane
git merge -q --no-edit main
bash "$GATE" HEAD >"$TMP/out" 2>&1
rc=$?
out="$(cat "$TMP/out")"
check "a lane that merged main is not stale" 1 "$rc" "$out" "^GATE FAIL "

# ---- a fresh pass on its way to main, with each kind of `stat`. GNU stat
# takes -f for a file system: given BSD's `-f %m FILE` it prints a report
# and fails. The gate must read the time with either, and one it cannot
# read must not let the run start as if nothing had passed.
mkdir "$TMP/stat-gnu" "$TMP/stat-bsd" "$TMP/stat-none"
cat >"$TMP/mtime.py" <<'EOF'
import os, sys
print(int(os.stat(sys.argv[1]).st_mtime))
EOF
cat >"$TMP/stat-gnu/stat" <<EOF
#!/bin/sh
case "\$1 \$2" in
  "-c %Y") exec python3 -I "$TMP/mtime.py" "\$3" ;;
  "-f "*) printf '  File: "%s"\n    ID: 0 Namelen: 255 Type: ext2/ext3\n' "\$3" ;;
esac
echo "stat: cannot read file system information for '\$2': No such file or directory" >&2
exit 1
EOF
cat >"$TMP/stat-bsd/stat" <<EOF
#!/bin/sh
[ "\$1 \$2" = "-f %m" ] && exec python3 -I "$TMP/mtime.py" "\$3"
echo "stat: illegal option -- c" >&2
exit 1
EOF
printf '#!/bin/sh\necho "?"\n' >"$TMP/stat-none/stat"
chmod +x "$TMP"/stat-*/stat
PASSED="$(git rev-parse HEAD)"
MAIN_WAS="$(git rev-parse main)"
git checkout -q -b sibling main
commit sibling
SIBLING="$(git rev-parse HEAD)"
fresh_pass() { # the only verdict is a pass of $PASSED, made now
  rm -f "$LF_GATE_DIR"/results/*
  echo "GATE PASS $PASSED [for the test]" >"$LF_GATE_DIR/results/$PASSED"
}
# Runs a gate of $SIBLING with PATH-DIRS first on PATH. Once it says that it
# waits, main moves to MOVE-TO (none: it stays). Sets rc, out and took, the
# seconds from the move (none: from the start) to the end. A run still
# there after 60 seconds is stopped: rc is then "stopped".
gate_run() { # PATH-DIRS GRACE [MOVE-TO]
  local run from=$SECONDS moved="" end=$((SECONDS + 60))
  : >"$TMP/out" # or the loop could read the run before
  PATH="$1:$PATH" LF_GATE_FF_GRACE_S="$2" bash "$GATE" "$SIBLING" >"$TMP/out" 2>&1 &
  run=$!
  rc=""
  while kill -0 "$run" 2>/dev/null; do
    if [ -n "${3:-}" ] && [ -z "$moved" ] && grep -q 'is not on main yet' "$TMP/out"; then
      git branch -q -f main "$3"
      moved=1 from=$SECONDS end=$((SECONDS + 60))
    fi
    if [ "$SECONDS" -ge "$end" ]; then
      kill "$run"
      rc=stopped
      break # one TERM: a second would cut its clean-up short
    fi
    sleep 0.2
  done
  wait "$run"
  rc="${rc:-$?}"
  took=$((SECONDS - from))
  out="$(cat "$TMP/out")"
  git branch -q -f main "$MAIN_WAS"
}
at_once() { # NAME: the last run ended well before its grace of 600 s
  if [ "$took" -lt 45 ]; then echo "ok   $1"; else
    echo "FAIL $1: it took $took s"
    FAILS=$((FAILS + 1))
  fi
}
for kind in gnu bsd none; do
  fresh_pass
  gate_run "$TMP/stat-$kind" 600 "$PASSED"
  check "$kind stat: a run waits for the fresh pass, and is stale once it is merged" 76 "$rc" "$out" "^GATE STALE "
  at_once "$kind stat: ... at once, not after the grace"
done
# Main moves to another commit: the pass cannot be merged any more.
git checkout -q -b other "$MAIN_WAS"
commit other
OTHER="$(git rev-parse HEAD)"
git checkout -q sibling
fresh_pass
gate_run "$TMP/stat-gnu" 600 "$OTHER"
check "main moves past the fresh pass: the waiting run is stale" 76 "$rc" "$out" "^GATE STALE "
at_once "... at once, not after the grace"
# The wait ends too when main stays, whatever cannot be read: the time of
# the pass, the clock as well, or a clock that stands still.
mkdir "$TMP/date-none" "$TMP/date-stuck"
printf '#!/bin/sh\nexit 1\n' >"$TMP/date-none/date"
chmod +x "$TMP/date-none/date"
for kind in "stat-none" "stat-none:date-none" "stat-gnu:date-none" "stat-gnu:date-stuck"; do
  fresh_pass
  printf '#!/bin/sh\n[ "$1" = +%%s ] && { echo %s; exit 0; }\nexec /bin/date "$@"\n' "$(date +%s)" >"$TMP/date-stuck/date"
  chmod +x "$TMP/date-stuck/date"
  gate_run "$TMP/${kind/:/:$TMP/}" 6
  check "$kind: the fresh pass is waited for" 1 "$rc" "$out" "is not on main yet"
  check "$kind: ... and for no longer than the grace" 1 "$rc" "$out" "^GATE FAIL "
done
for kind in gnu bsd; do
  fresh_pass
  touch -t 202001010000 "$LF_GATE_DIR/results/$PASSED"
  gate_run "$TMP/stat-$kind" 20
  if [ "$rc" = 1 ] && ! grep -q -e 'is not on main yet' -e 'unbound variable' <<<"$out"; then
    echo "ok   $kind stat: an old pass is not waited for"
  else
    echo "FAIL $kind stat: an old pass (exit $rc), output:"
    printf '%s\n' "$out" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  fi
done

# ---- the plan: the slow set and the docs re-check, read from --plan in a
# throwaway workspace with the two crates the slow set names.
rm -rf "$LF_GATE_DIR"
git init -q -b main "$TMP/ws"
cd "$TMP/ws" || exit 1
mkdir -p docs
printf '[workspace]\nresolver = "2"\nmembers = ["crates/*"]\n' >Cargo.toml
for c in lanternfish-server lanternfish-daemon; do
  mkdir -p "crates/$c/src/web"
  printf '[package]\nname = "%s"\nversion = "0.0.0"\nedition = "2021"\n' "$c" >"crates/$c/Cargo.toml"
  # With a test: a gate that ran none fails.
  printf '//! A toy crate.\n#[test]\nfn t() {}\n' >"crates/$c/src/lib.rs"
done
# The real tree's toolchain pin, so that fmt and clippy are there.
cp "$(dirname "$GATE")/../rust-toolchain.toml" . 2>/dev/null || true
mkdir -p scripts
printf '#!/usr/bin/env bash\nexit 0\n' >scripts/check-no-local-paths.sh
printf 'import sys\nsys.exit(0)\n' >scripts/third-party-licenses.py
# A full gate that finds no script test file fails.
printf '#!/usr/bin/env bash\nexit 0\n' >scripts/a-test.sh
# The gate runs cargo with --locked.
cargo generate-lockfile --offline 2>"$TMP/out" || { cat "$TMP/out"; exit 1; }
git add . && git commit -q -m base
bash "$GATE" --status >/dev/null # makes the gate directory
full_pass() { # SECONDS ago, [the repository it is of]: a full pass is on record
  printf '%s a full pass, for the test\nrepository=%s\n' "$(($(date +%s) - $1))" "${2-$(cd "$TMP/ws/.git" && pwd -P)}" >"$LF_GATE_DIR/last-full"
}
full_pass 0

plan() { bash "$GATE" --plan "${1:-HEAD}" 2>&1; }
has() { # name, output, pattern
  if grep -q -- "$3" <<<"$2"; then echo "ok   $1"; else
    echo "FAIL $1:"
    printf '%s\n' "$2" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  fi
}
hasnt() {
  if grep -q -- "$3" <<<"$2"; then
    echo "FAIL $1:"
    printf '%s\n' "$2" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  else echo "ok   $1"; fi
}

if cargo nextest --version >/dev/null 2>&1; then
  git checkout -q -b web main
  echo "// x" >crates/lanternfish-server/src/web/x.rs
  git add . && git commit -q -m web
  out="$(plan)"
  has "a change under web/ leaves the server's slow programs to the full gate" "$out" \
    "slow set deferred to full: fuzz_qs, fuzz_canon, fuzz_oracle, sb_import_differential (4 programs)$"

  git checkout -q -b parser main
  echo "// x" >crates/lanternfish-server/src/qs.rs
  git add . && git commit -q -m parser
  out="$(plan)"
  hasnt "a change to the parser runs them" "$out" "fuzz_"

  out="$(bash "$GATE" --plan --full HEAD 2>&1)"
  hasnt "a full gate defers nothing" "$out" "slow set deferred"
else
  echo "skip the slow-set plans: cargo-nextest is not installed"
fi

# The plan cannot be computed (here: a crate's manifest that cargo cannot
# read): the full run that stands in runs the same script test files as a
# planned full run (R32). On a branch of its own, so that no other run here
# picks the files up; one name matches two patterns and is listed once.
git checkout -q -b noplan main
mkdir -p ops/x eval
printf '#!/usr/bin/env bash\nexit 0\n' >scripts/a-test.sh
printf '#!/usr/bin/env bash\nexit 0\n' >scripts/test-b-test.sh
printf '#!/usr/bin/env bash\nexit 0\n' >ops/x/pilot-test.sh
printf 'import sys\nsys.exit(0)\n' >eval/test_y.py
echo "not toml [" >>crates/lanternfish-daemon/Cargo.toml
git add . && git commit -q -m noplan
out="$(plan)"
has "a plan that cannot be computed is a full run" "$out" "^gate: full: the plan could not be computed"
has "... of every crate" "$out" "^  tests: --workspace$"
has "... with lint" "$out" "^  lint: fmt and clippy$"
full_files="$(bash "$GATE" --plan --full HEAD 2>&1 | grep '^  test files: ')"
has "a planned full run lists the toy's test files" "$full_files" \
  "^  test files: eval/test_y.py ops/x/pilot-test.sh scripts/a-test.sh scripts/test-b-test.sh$"
if [ -n "$full_files" ] && [ "$(grep '^  test files: ' <<<"$out")" = "$full_files" ]; then
  echo "ok   and the run that stands in for it runs the same test files"
else
  echo "FAIL the fallback full run's test files differ from a planned full run's:"
  printf '%s\n' "$out" | sed 's/^/    /'
  FAILS=$((FAILS + 1))
fi
# A real run of it fails (no workspace cargo can read) but runs the files.
bash "$GATE" HEAD >"$TMP/out" 2>&1
log="$(sed -n 's/.*, log \(.*\.log\))$/\1/p' "$TMP/out" | tail -1)"
has "the fallback full run runs the script test files" "$(cat "$log" 2>&1)" "^-- ops/x/pilot-test.sh$"
git checkout -q main

# ---- what is read back empty never means less work
kept="$(cat "$LF_GATE_DIR/last-full")"
git checkout -q -b readback main
echo "// r" >crates/lanternfish-daemon/src/r.rs
git add . && git commit -q -m readback
for v in "" "soon a full pass"; do
  echo "$v" >"$LF_GATE_DIR/last-full"
  out="$(plan)"
  check "a record of the last full pass that holds '$v' is none" 0 $? "$out" "^gate: full: no full pass is recorded on this machine"
done
full_pass 86400
has "a full pass of a day ago is too old for a scoped run" "$(plan)" "^gate: full: the last full pass is more than 24 hours old"
full_pass 86000
has "... and a younger one is not" "$(plan)" "^gate: scoped: "
echo "$kept" >"$LF_GATE_DIR/last-full"
git checkout -q -b samefiles main
git commit -q --allow-empty -m empty
out="$(plan)"
check "a commit that changes no file is a full run, not an empty one" 0 $? "$out" "^gate: full: the commit changes no file"
git checkout -q readback
out="$(
  find() { command find "$@"; return 1; }
  export -f find
  plan
)"
check "script test files that cannot be listed: no plan" 1 $? "$out" "^GATE FAIL .*: the script test files could not be listed"
out="$(
  git() { case "$1 ${2:-} ${3:-} ${4:-}" in ("diff --name-only --no-renames "[0-9a-f]*) return 128 ;; esac; command git "$@"; }
  export -f git
  plan
)"
check "a change that cannot be read for the Linux tier's advice: --plan fails" 1 $? "$out" "^GATE FAIL .*: the change could not be read"
out="$(
  find() { case "$*" in (*-mindepth*) return 1 ;; esac; command find "$@"; }
  # (But for the names of the environment, without which the gate does not begin.)
  python3() { case "$*" in (*os.environb*) command python3 "$@" ;; (*) return 120 ;; esac; }
  export -f find python3
  plan
)"
check "no plan, and no list for the run that stands in for it: --plan fails" 1 $? "$out" "^GATE FAIL .*: the script test files could not be listed"
out="$(env -u HOME bash "$GATE" --plan HEAD 2>&1)"
check "HOME unset is refused with the reason, also with LF_GATE_DIR" 2 $? "$out" "^gate: HOME is not set; .*LF_GATE_DIR"
# A plan that is altered between its making and its use, wherever: a crate, a
# lane's test files and a slow program that is left out are all in this one.
git checkout -q -b sealed main
mkdir -p crates/lanternfish-extra/src
sed 's/lanternfish-daemon/lanternfish-extra/' crates/lanternfish-daemon/Cargo.toml >crates/lanternfish-extra/Cargo.toml
touch crates/lanternfish-extra/src/lib.rs
echo "// s" >crates/lanternfish-daemon/src/s.rs
echo 'exit 0' >scripts/b-test.sh
git add . && git commit -q -m sealed
out="$(plan)"
check "a change to two crates and scripts/ is scoped to them" 0 $? "$out" "^gate: scoped: lanternfish-daemon, lanternfish-extra; scripts"
has "... with both crates" "$out" "^  tests: -p lanternfish-daemon -p lanternfish-extra$"
has "... and both test files" "$out" "^  test files: scripts/a-test.sh scripts/b-test.sh$"
altered() { # what is altered, a sed script for the plan's lines, the gate's arguments
  out="$(
    export PLAN_EDIT="$2"
    python3() {
      if [ "$2" != -c ] || [[ "$3" != *WHY_FULL* ]]; then command python3 "$@"; return; fi
      command python3 "$@" >"$TMP/plan.made"
      sed "$PLAN_EDIT" "$TMP/plan.made" | tee "$TMP/plan.read"
    }
    export -f python3
    export TMP
    bash "$GATE" --plan "${@:3}" 2>&1
  )"
  check "a plan with $1 is refused" 1 $? "$out" "^GATE FAIL .*: the plan is not the one that was made"
  # (Or the check above has shown nothing.)
  ! cmp -s "$TMP/plan.made" "$TMP/plan.read" || { echo "FAIL ... the plan was not altered"; FAILS=$((FAILS + 1)); }
}
altered "a test file dropped" '4s/ [^ ]*$//' HEAD
altered "no test file" '4s/.*//' HEAD
altered "a test file named twice" '4s/[^ ]*$/& &/' HEAD
altered "a changed crate dropped" '3s/ -p lanternfish-extra//' HEAD
altered "a crate for another" '3s/extra/server/' HEAD
altered "another tier" '1s/scripts/docs/' HEAD
altered "no lint" '2s/1/0/' HEAD
altered "a line less" 4d HEAD
altered "a line more" 4p HEAD
altered "a line after its seal" '$p' HEAD
altered "no seal" '$d' HEAD
altered "another seal" '$s/^./x/' HEAD
altered "a space more" '3s/$/ /' HEAD
altered "two lines exchanged" '2{h;d;};3{G;}' HEAD
altered "a program left out that must run" '6s/$/fuzz_qs/' HEAD
altered "a filter that leaves out more" '5s/$/ | all()/' HEAD
altered "a full tier and a test file dropped" '4s/ [^ ]*$//' --full HEAD
altered "a full tier and one crate" '3s/.*/-p lanternfish-daemon/' --full HEAD
altered "a full tier without lint" '2s/1/0/' --full HEAD
if cargo nextest --version >/dev/null 2>&1; then
  altered "no word of the program that is left out" '6s/.*//' HEAD
  altered "no filter for it" '5s/.*//' HEAD
fi
# Each directory of tests, alone, together, and without tests; a document
# whose name begins as a crate's does.
git checkout -q -b dirs main
mkdir -p eval ops/x docs
echo 'import sys' >eval/test_e.py
echo 'exit 0' >ops/x/o-test.sh
git add . && git commit -q -m "tests in all three"
dirs_base="$(git rev-parse HEAD)"
scope() { # name, the pattern of the tier, the test files, the files that change
  git checkout -q --detach "$dirs_base"
  local f
  for f in "${@:4}"; do echo '# more' >>"$f"; done
  git add . && git commit -q -m "$1"
  out="$(LF_GATE_BASE=dirs plan)"
  check "$1" 0 $? "$out" "^gate: scoped: $2"
  has "... its test files" "$out" "^  test files: $3$"
}
# They use each other's scripts: a change to one directory runs the tests of all.
all_three="eval/test_e.py ops/x/o-test.sh scripts/a-test.sh"
scope "a change to eval/" "eval;" "$all_three" eval/test_e.py
scope "a change to ops/" "ops;" "$all_three" ops/x/o-test.sh
scope "a change to scripts/" "scripts;" "$all_three" scripts/a-test.sh
scope "a change to all three" "eval; ops; scripts;" "$all_three" scripts/note ops/note eval/note
git checkout -q dirs && git rm -q ops/x/o-test.sh && mkdir -p ops && echo x >ops/x.txt && git add . && git commit -q -m "no tests in ops/"
dirs_base="$(git rev-parse HEAD)"
scope "a change to a directory without tests" "ops;" "eval/test_e.py scripts/a-test.sh" ops/note
scope "a document at the top named as a crate" "lanternfish-daemon.md;" none lanternfish-daemon.md
has "... without lint" "$out" "^  lint: none$"
git checkout -q readback
bash "$GATE" --plan HEAD >&- 2>"$TMP/out"
check "a plan that cannot be printed: --plan fails" 1 $? "$(cat "$TMP/out")" "the plan could not be printed"
git checkout -q main

# A change to a crate runs the tests of all that depend on it, however far away.
git checkout -q -b chain main
for c in low mid top apart; do
  mkdir -p "crates/toy-$c/src" && : >"crates/toy-$c/src/lib.rs"
  printf '[package]\nname = "toy-%s"\nversion = "0.0.0"\nedition = "2021"\n[dependencies]\n' "$c" >"crates/toy-$c/Cargo.toml"
done
echo 'toy-low = { path = "../toy-low" }' >>crates/toy-mid/Cargo.toml
echo 'toy-mid = { path = "../toy-mid" }' >>crates/toy-top/Cargo.toml
# (One that comes before what it depends on, however the crates are sorted.)
mkdir -p crates/toy-early/src && : >crates/toy-early/src/lib.rs
printf '[package]\nname = "toy-early"\nversion = "0.0.0"\nedition = "2021"\n[dependencies]\ntoy-top = { path = "../toy-top" }\n' >crates/toy-early/Cargo.toml
git add . && git commit -q -m chain
git checkout -q -b link
echo "// l" >crates/toy-low/src/l.rs
git add . && git commit -q -m link
out="$(LF_GATE_BASE=chain plan)"
has "a change to a crate tests what depends on it, directly or not" "$out" "^  tests: -p lanternfish-daemon -p toy-early -p toy-low -p toy-mid -p toy-top$"
git checkout -q main

# The Linux tier is advised for sync code (R57), and only in --plan.
git checkout -q -b sync main
echo "// s" >crates/lanternfish-daemon/src/sync.rs
git add . && git commit -q -m sync
out="$(plan)"
has "a change to the daemon's sync code advises the Linux tier" "$out" \
  "^  linux tier advised: scripts/gate-linux.sh $(git rev-parse --short HEAD)$"
git checkout -q -b notsync main
echo "// n" >crates/lanternfish-daemon/src/n.rs
git add . && git commit -q -m notsync
out="$(plan)"
hasnt "other daemon code does not" "$out" "linux tier advised"
git checkout -q main

# X passed; main then gained a document; Y merges main into X.
git checkout -q -b lane2 main
echo "// y" >crates/lanternfish-daemon/src/y.rs
git add . && git commit -q -m lane2
X="$(git rev-parse HEAD)"
echo "GATE PASS $(git rev-parse --short "$X") [scoped: lanternfish-daemon] (then)" >"$LF_GATE_DIR/results/$X"
proof() { # base, tests, deferred, lint: what the gate records beside a pass
  printf "tree=${5:-$X}"'\nbase=%s\nbase_tip=x\nlint=%s\ntests=%s\nscripts=\nslow=%s\nend=1\n' "$1" "${4:-1}" "$2" "${3:-}" >"$LF_GATE_DIR/proof/$X"
}
proof main "-p lanternfish-daemon"
git checkout -q main
echo d >docs/d.md
git add . && git commit -q -m doc
git checkout -q lane2
git merge -q --no-edit main
out="$(plan)"
has "main moved by documents only: a docs re-check" "$out" "^gate: docs re-check of $(git rev-parse --short "$X")"
has "a docs re-check runs fmt, not clippy" "$out" "lint: fmt$"

out="$(bash "$GATE" --plan --full HEAD 2>&1)"
has "--full is never a docs re-check" "$out" "^gate: full: "

out="$(bash "$GATE" --plan --stale-ok HEAD 2>&1)"
has "--stale-ok is never a docs re-check" "$out" "^gate: scoped: "

rm "$LF_GATE_DIR/proof/$X"
out="$(plan)"
has "a pass with no record of what it ran is no proof" "$out" "^gate: scoped: "
proof other "-p lanternfish-daemon"
out="$(plan)"
has "a pass measured against another base is no proof" "$out" "^gate: scoped: "
proof main "-p lanternfish-server"
out="$(plan)"
has "a pass that did not run this commit's tests is no proof" "$out" "^gate: scoped: "
proof main "--workspace"
out="$(plan)"
has "a full pass covers any scoped plan" "$out" "^gate: docs re-check of "
proof main "-p lanternfish-daemon" "" 1 "$(git rev-parse main)"
out="$(plan)"
has "a pass whose record names another tree, or none, is no proof" "$out" "^gate: scoped: "
proof main "-p lanternfish-daemon"
allow() { # what the record of the pass says was allowed
  proof main "-p lanternfish-daemon"
  { sed '$d' "$LF_GATE_DIR/proof/$X" && printf 'allowed=%s\nend=1\n' "$1"; } >"$TMP/proof" && cp "$TMP/proof" "$LF_GATE_DIR/proof/$X"
  out="$(plan)"
}
allow "skipped themselves: 2 tests"
has "tests that skipped themselves in a pass are named again by its docs re-check" "$out" "^gate: docs re-check of .* passed with: skipped themselves: 2 tests"
for v in "the caller sets X" "cargo's configuration outside the commit sets x"; do
  allow "$v, more"
  has "a pass whose record says '$v' is no proof" "$out" "^gate: scoped: "
done
proof main "-p lanternfish-daemon"
sed -i.bak 's/^base=main/gate=another\nbase=main/' "$LF_GATE_DIR/proof/$X" && rm "$LF_GATE_DIR/proof/$X.bak"
out="$(plan)"
has "a pass under a gate that was not the commit's is no proof" "$out" "^gate: scoped: "
proof main "-p lanternfish-daemon" "" 0
out="$(plan)"
has "a pass that ran no lint is no proof" "$out" "^gate: scoped: "
proof main "-p lanternfish-daemon" "fuzz_qs"
out="$(plan)"
has "a pass that deferred a program this commit would run is no proof" "$out" "^gate: scoped: "
proof main "-p lanternfish-daemon"
sed -i.bak '$d' "$LF_GATE_DIR/proof/$X" && rm "$LF_GATE_DIR/proof/$X.bak"
out="$(plan)"
has "a record cut short is no proof" "$out" "^gate: scoped: "
proof main "-p lanternfish-daemon"

# The same result and record under a name that is not a full commit id.
cp "$LF_GATE_DIR/results/$X" "$LF_GATE_DIR/results/HEAD~1"
cp "$LF_GATE_DIR/proof/$X" "$LF_GATE_DIR/proof/HEAD~1"
mv "$LF_GATE_DIR/results/$X" "$TMP/x-result"
out="$(plan)"
has "a result not named by a full commit id is no proof" "$out" "^gate: scoped: "
rm "$LF_GATE_DIR/results/HEAD~1" "$LF_GATE_DIR/proof/HEAD~1"
mv "$TMP/x-result" "$LF_GATE_DIR/results/$X"

echo "GATE PASS x [docs re-check of y] (then)" >"$LF_GATE_DIR/results/$X"
out="$(plan)"
has "a docs re-check is not the proof of another" "$out" "^gate: scoped: "
echo "GATE FAIL x: test [scoped: lanternfish-daemon] (then)" >"$LF_GATE_DIR/results/$X"
out="$(plan)"
has "a failed gate is no proof" "$out" "^gate: scoped: "
echo "GATE PASS x [scoped: lanternfish-daemon] (then)" >"$LF_GATE_DIR/results/$X"

# A commit of the lane's own on top of X, even of documents, is a normal run.
echo e >docs/e.md
git add . && git commit -q -m "lane doc"
out="$(plan)"
has "a commit of the lane's own after X is a normal run" "$out" "^gate: scoped: "
git reset -q --hard HEAD~1

# main moves by a document that is in a crate, whose tests can read it.
MAIN_WAS="$(git rev-parse main)"
git checkout -q main
echo n >crates/lanternfish-server/notes.md
git add . && git commit -q -m "a crate's document"
git checkout -q lane2
git merge -q --no-edit main
out="$(plan)"
has "main moved by a document in a crate's directory: a normal run" "$out" "^gate: scoped: "
git reset -q --hard HEAD~1
git branch -q -f main "$MAIN_WAS"

# What X ran of the script tests counts as what it ran of the crates does.
git checkout -q -b lane3 main
echo "// y" >crates/lanternfish-daemon/src/y3.rs
echo 'exit 0' >scripts/c-test.sh
git add . && git commit -q -m lane3
X3="$(git rev-parse HEAD)"
echo "GATE PASS x [scoped: lanternfish-daemon; scripts] (then)" >"$LF_GATE_DIR/results/$X3"
git checkout -q main
echo d3 >docs/d3.md
git add . && git commit -q -m doc3
git checkout -q lane3
git merge -q --no-edit main
for v in "scripts/a-test.sh scripts/c-test.sh" "scripts/a-test.sh" ""; do
  printf 'tree=%s\nbase=main\nbase_tip=x\nlint=1\ntests=--workspace\nscripts=%s\nslow=\nend=1\n' "$X3" "$v" >"$LF_GATE_DIR/proof/$X3"
  if [ "$v" = "scripts/a-test.sh scripts/c-test.sh" ]; then
    has "a pass that ran this commit's script tests is proof" "$(plan)" "^gate: docs re-check of "
  else
    has "a pass that ran of this commit's script tests only '$v' is no proof" "$(plan)" "^gate: scoped: "
  fi
done
rm "$LF_GATE_DIR/results/$X3" "$LF_GATE_DIR/proof/$X3"
git checkout -q lane2
git branch -q -f main "$MAIN_WAS"

# main moves by code: the merge brings a file outside docs/.
git checkout -q main
echo "// z" >crates/lanternfish-server/src/z.rs
git add . && git commit -q -m code
git checkout -q lane2
git merge -q --no-edit main
out="$(plan)"
has "main moved by code: a normal run" "$out" "^gate: scoped: "

# A file moved out of a crate is a change to the crate, not to its new place.
git checkout -q -b mover main
echo data >crates/lanternfish-server/data.txt
git add . && git commit -q -m data
git checkout -q main
git merge -q --no-edit mover
git checkout -q -b moved main
git mv crates/lanternfish-server/data.txt docs/data.txt
git commit -q -m "move it"
out="$(plan)"
has "a file moved from a crate into docs/ is a change to the crate" "$out" "^gate: scoped: lanternfish-server"

out="$(LF_GATE_BASE=mian bash "$GATE" --plan HEAD 2>&1)"
check "a base branch that does not exist is refused" 2 $? "$out" "no such base branch: mian"
out="$(LF_GATE_BASE=lane2 bash "$GATE" --plan HEAD 2>&1)"
has "another base is named in the plan" "$out" "; base lane2@"

# ---- real runs that pass, in the toy workspace: what a pass leaves behind.
run() { # the gate's arguments; sets rc and out
  bash "$GATE" "$@" >"$TMP/out" 2>&1
  rc=$?
  out="$(cat "$TMP/out")"
}
if cargo nextest --version >/dev/null 2>&1; then
  export LF_GATE_FF_GRACE_S=0
  git checkout -q main
  MAIN="$(git rev-parse HEAD)"
  rm -f "$LF_GATE_DIR/last-full"
  run --full main
  check "a full gate of main's tip passes in the toy workspace" 0 "$rc" "$out" "^GATE PASS .*\[full: "
  hasnt "... and does not speak of tests that did not run" "$out" "no other test ran"
  if [ -f "$LF_GATE_DIR/last-full" ]; then echo "ok   it counts as the day's full gate"; else
    echo "FAIL a full pass of main's tip did not record last-full"
    FAILS=$((FAILS + 1))
  fi
  has "the pass leaves a whole record" "$(cat "$LF_GATE_DIR/proof/$MAIN" 2>&1)" "^end=1$"
  has "the record names its base" "$(cat "$LF_GATE_DIR/proof/$MAIN" 2>&1)" "^base=main$"
  has "the record names what ran" "$(cat "$LF_GATE_DIR/proof/$MAIN" 2>&1)" "^tests=--workspace$"

  # A test that always fails, and one that fails at its first try, with a
  # configuration that hides both: both fail, and the configuration is refused.
  git checkout -q -b hidden main
  mkdir .config crates/lanternfish-server/tests
  cat >crates/lanternfish-server/tests/hidden.rs <<'RS'
#[test]
fn always() {
    panic!();
}
#[test]
fn once() {
    assert_ne!(std::env::var("NEXTEST_ATTEMPT").as_deref(), Ok("1"));
}
RS
  cat >.config/nextest.toml <<'TOML'
[profile.default]
default-filter = "not test(=always)"
retries = 2
[[profile.default.overrides]]
filter = "test(=once)"
retries = 3
TOML
  git add . && git commit -q -m hidden
  run --full HEAD
  check "tests that the commit's nextest configuration hides: GATE FAIL" 1 "$rc" "$out" "^GATE FAIL [0-9a-f]*: config test \["
  has "... both ran, and both failed" "$out" "^  tests: 2 passed, 2 failed, 0 ignored"
  has "... and the gate names what it refuses" "$out" "^  refused: .config/nextest.toml sets profile.default.default-filter:"
  git checkout -q main

  # A crate's version changes and the lock file does not: cargo would write it.
  git checkout -q -b stalelock main
  sed 's/0\.0\.0/0.0.1/' crates/lanternfish-server/Cargo.toml >"$TMP/toml" && cp "$TMP/toml" crates/lanternfish-server/Cargo.toml
  git add . && git commit -q -m stalelock
  run --full HEAD
  check "a lock file that does not fit the manifests: GATE FAIL, and nobody writes it" 1 "$rc" "$out" "^GATE FAIL [0-9a-f]*: clippy "
  hasnt "... so the tree is still the commit's" "$out" "not the commit's"
  # Without lint, the tests alone.
  run --full main
  git checkout -q -b stalelock2 main
  git checkout -q stalelock -- crates && git commit -q -m stalelock2
  printf '%s\n' 'cargo() { [ "$1 $2" = "clippy --workspace" ] || command cargo "$@"; }' 'source "$1" --full HEAD' >"$TMP/nolint.sh"
  bash "$TMP/nolint.sh" "$GATE" >"$TMP/out" 2>&1
  check "... the tests and the doctests fail too" 1 $? "$(cat "$TMP/out")" "^GATE FAIL [0-9a-f]*: build test doctest "

  # Another checkout is built in the gate's target directory after the gate's own
  # checkout: there the test passes, in the commit it fails.
  git checkout -q -b leftover main
  sed 's/fn t() {}/fn t() {\n    panic!();\n}/' crates/lanternfish-server/src/lib.rs >"$TMP/lib.rs" && cp "$TMP/lib.rs" crates/lanternfish-server/src/lib.rs
  git add . && git commit -q -m leftover
  run --full HEAD
  check "(a test that fails: GATE FAIL)" 1 "$rc" "$out" "^GATE FAIL [0-9a-f]*: test \["
  git worktree add -q --detach "$TMP/beside" main
  # (With the gate's PATH: the caller's may have cargo and no rustdoc.)
  sed -n '/^for d in .*\.cargo\/bin/,/^export PATH$/p' "$GATE" >"$TMP/path"
  (cd "$TMP/beside" && . "$TMP/path" && sleep 1 && CARGO_TARGET_DIR="$LF_GATE_DIR/target" CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
    cargo test --workspace >"$TMP/out" 2>&1) || { echo "FAIL (the other checkout is built)"; sed 's/^/    /' "$TMP/out"; FAILS=$((FAILS + 1)); }
  run --full HEAD
  check "a build of another checkout in the gate's target directory is not tested in place of the commit" 1 "$rc" "$out" "^GATE FAIL [0-9a-f]*: test \["
  has "... and the gate says why it builds anew" "$out" "^gate: the build cache is not as a gate left it"
  run --full main
  hasnt "after a run of the gate's own nothing is built anew" "$out" "the build cache is not as a gate left it"

  # Clippy looks at the tests too, and at a crate's own (cfg(test)).
  git checkout -q -b lints main
  mkdir -p crates/lanternfish-server/tests
  printf '#[test]\nfn t() {\n    let v = vec![1];\n    assert!(v.len() != 0);\n}\n' >crates/lanternfish-server/tests/lints.rs
  git add . && git commit -q -m lints
  run --full HEAD
  check "a warning of clippy's in a test alone: GATE FAIL" 1 "$rc" "$out" "^GATE FAIL [0-9a-f]*: clippy \["
  git checkout -q main

  # Settings of clippy and rustfmt above the worktree and in the home directory.
  git checkout -q -b settings main
  printf 'pub fn  many(_: u8, _: u8, _: u8, _: u8, _: u8, _: u8, _: u8, _: u8) {}\n' >>crates/lanternfish-server/src/lib.rs
  git add . && git commit -q -m settings
  mkdir -p "$TMP/xdg/rustfmt"
  echo 'disable_all_formatting = true' | tee "$TMP/rustfmt.toml" >"$TMP/xdg/rustfmt/rustfmt.toml"
  echo 'too-many-arguments-threshold = 99' >"$TMP/clippy.toml"
  XDG_CONFIG_HOME="$TMP/xdg" run --full HEAD
  check "settings above the worktree do not allow what the commit forbids: GATE FAIL" 1 "$rc" "$out" "^GATE FAIL [0-9a-f]*: fmt clippy "
  rm "$TMP/rustfmt.toml" "$TMP/clippy.toml"
  git checkout -q main

  run --full main
  cp "$LF_GATE_DIR/last-full" "$LF_GATE_DIR/last-full.kept"
  sleep 1
  run main~1
  check "an older commit on main passes, in full" 0 "$rc" "$out" "^GATE PASS .*\[full: "
  if cmp -s "$LF_GATE_DIR/last-full" "$LF_GATE_DIR/last-full.kept"; then
    echo "ok   and does not count as the day's full gate"
  else
    echo "FAIL a full pass of an old commit refreshed last-full"
    FAILS=$((FAILS + 1))
  fi

  # A lane behind main, gated on purpose: said in the verdict, no record.
  git checkout -q -b behind main~1
  echo "// b" >crates/lanternfish-daemon/src/b.rs
  git add . && git commit -q -m behind
  BEHIND="$(git rev-parse HEAD)"
  run --stale-ok --full HEAD
  check "--stale-ok passes a stale commit and says so" 0 "$rc" "$out" "^GATE PASS .*stale-ok: lacks main's tip"
  if [ -e "$LF_GATE_DIR/proof/$BEHIND" ]; then
    echo "FAIL a stale-ok pass left a record a docs re-check could use"
    FAILS=$((FAILS + 1))
  else echo "ok   a stale-ok pass leaves no record"; fi
  if cmp -s "$LF_GATE_DIR/last-full" "$LF_GATE_DIR/last-full.kept"; then
    echo "ok   and does not count as the day's full gate"
  else
    echo "FAIL a stale-ok full pass refreshed last-full"
    FAILS=$((FAILS + 1))
  fi

  # A full pass against another base than main.
  git branch -q -f elsewhere main
  LF_GATE_BASE=elsewhere run --full main
  check "a full gate against another base passes and names it" 0 "$rc" "$out" "^GATE PASS .*; base elsewhere@"
  if cmp -s "$LF_GATE_DIR/last-full" "$LF_GATE_DIR/last-full.kept"; then
    echo "ok   and does not count as the day's full gate"
  else
    echo "FAIL a full pass against another base refreshed last-full"
    FAILS=$((FAILS + 1))
  fi

  # A fresh pass that has not reached main: the next run waits for it. The
  # lanes touch the importer, so no slow program is deferred: the toy has
  # none, and nextest refuses a filter that matches nothing.
  git checkout -q -b first main
  echo "// f" >crates/lanternfish-daemon/src/sbimport_f.rs
  git add . && git commit -q -m first
  FIRST="$(git rev-parse HEAD)"
  git checkout -q -b second main
  echo "// s" >crates/lanternfish-daemon/src/sbimport_s.rs
  git add . && git commit -q -m second
  run first
  check "the first lane passes" 0 "$rc" "$out" "^GATE PASS "
  export LF_GATE_FF_GRACE_S=4
  run second
  has "the next run waits for the first lane's merge" "$out" "passed a moment ago and is not on main yet"
  check "and runs when the grace is over and main has not moved" 0 "$rc" "$out" "^GATE PASS "
  run first
  git checkout -q --detach
  (sleep 2 && git branch -q -f main "$FIRST") &
  export LF_GATE_FF_GRACE_S=30
  run second
  wait
  check "main moved while it waited: stale at once, nothing built" 76 "$rc" "$out" "^GATE STALE "
  export LF_GATE_FF_GRACE_S=0

  # What tests leave in the cache's temp directory is removed by a run, and
  # nothing beside it is.
  mkdir -p "$LF_GATE_DIR/target/tmp/.tmpLEFT/idx" "$LF_GATE_DIR/target/keep"
  echo x >"$LF_GATE_DIR/target/tmp/.tmpLEFT/idx/f"
  echo x >"$LF_GATE_DIR/target/tmp/plain"
  mkdir -p "$LF_GATE_DIR/target/tmp/cached/ro/sub"
  echo x >"$LF_GATE_DIR/target/tmp/cached/ro/sub/f"
  chmod -R a-w "$LF_GATE_DIR/target/tmp/cached/ro"
  echo x >"$LF_GATE_DIR/target/keep/f"
  echo x >"$LF_GATE_DIR/beside"
  run --stale-ok second
  check "a run with left-over test directories passes" 0 "$rc" "$out" "^GATE PASS "
  if [ -d "$LF_GATE_DIR/target/tmp" ] && [ -z "$(ls -A "$LF_GATE_DIR/target/tmp")" ]; then
    echo "ok   the cache's temp directory is emptied"
  else
    echo "FAIL the run left entries in target/tmp: $(ls -A "$LF_GATE_DIR/target/tmp" 2>&1)"
    FAILS=$((FAILS + 1))
  fi
  if [ -f "$LF_GATE_DIR/target/keep/f" ] && [ -f "$LF_GATE_DIR/beside" ]; then
    echo "ok   and nothing beside it is touched"
  else
    echo "FAIL the clean-up removed something outside target/tmp"
    FAILS=$((FAILS + 1))
  fi

  # A scoped run that leaves a slow program to the full gate says how many
  # programs and tests it left out (R32). main gains a toy
  # sb_import_differential, with two tests and one ignored, and another
  # program with an ignored test, so that "ignored" and "deferred" differ.
  git checkout -q main
  mkdir -p crates/lanternfish-daemon/tests
  printf '#[test]\nfn a() {}\n#[test]\nfn b() {}\n#[test]\n#[ignore]\nfn c() {}\n' \
    >crates/lanternfish-daemon/tests/sb_import_differential.rs
  printf '#[test]\nfn d() {}\n#[test]\n#[ignore]\nfn e() {}\n' >crates/lanternfish-daemon/tests/other.rs
  git add . && git commit -q -m "slow toy"
  git checkout -q -b deferlane main
  echo "// n" >crates/lanternfish-daemon/src/n2.rs
  git add . && git commit -q -m deferlane
  run HEAD
  check "a scoped run that defers a slow program passes" 0 "$rc" "$out" \
    "^GATE PASS .*slow set deferred to full: sb_import_differential (1 program, 2 tests); no other test ran\]"
  has "its count line says what was deferred apart from what was ignored" "$out" \
    "^  tests: 2 passed, 0 failed, 1 ignored or left out; deferred to the full gate and not counted here: 2 tests (1 program)$"

  # A listing that hangs is stopped after its bound, and changes nothing
  # but the words: the toy slow program sleeps 150 s when listed, longer
  # than the check allows.
  git checkout -q main
  printf '\n[[test]]\nname = "sb_import_differential"\nharness = false\n' >>crates/lanternfish-daemon/Cargo.toml
  printf 'fn main() {\n    if std::env::args().any(|a| a == "--list") {\n        std::thread::sleep(std::time::Duration::from_secs(150));\n    }\n}\n' \
    >crates/lanternfish-daemon/tests/sb_import_differential.rs
  git add . && git commit -q -m "slow toy that hangs when listed"
  git checkout -q -b hanglane main
  echo "// n" >crates/lanternfish-daemon/src/n3.rs
  git add . && git commit -q -m hanglane
  listing() { # the toy's listing, where it runs: one that has ended and that
    # its parent has not waited for yet does not
    local p
    for p in $(pgrep -f "$LF_GATE_DIR/target/.*sb_import_differential.* --list"); do
      case "$(ps -o stat= -p "$p" 2>/dev/null)" in "" | Z*) ;; *) echo "$p" ;; esac
    done
  }
  t0=$(date +%s)
  LF_GATE_LIST_S=3 run HEAD
  took=$(($(date +%s) - t0))
  if [ -z "$(listing)" ]; then echo "ok   a listing that hangs is ended"; else
    echo "FAIL a listing that hung still runs: $(listing)"
    FAILS=$((FAILS + 1))
  fi
  check "a listing that hangs: the run still passes" 0 "$rc" "$out" \
    "^GATE PASS .*slow set deferred to full: sb_import_differential (1 program); no other test ran\]"
  has "and says the tests were not counted" "$out" \
    "not counted here: 1 program (tests not counted)$"
  if [ "$took" -lt 120 ]; then echo "ok   and within the bound (${took} s)"; else
    echo "FAIL a hanging listing held the run for $took s"
    FAILS=$((FAILS + 1))
  fi

  # A gate stopped while the listing hangs leaves nothing of it behind.
  git checkout -q -b termlane main
  echo "// n" >crates/lanternfish-daemon/src/n4.rs
  git add . && git commit -q -m termlane
  LF_GATE_LIST_S=300 bash "$GATE" HEAD >"$TMP/out" 2>&1 &
  G=$!
  for _ in $(seq 1 1200); do
    [ -z "$(listing)" ] && kill -0 "$G" 2>/dev/null || break
    sleep 0.1
  done
  if [ -z "$(listing)" ]; then
    echo "FAIL the listing was not found; output:"
    sed 's/^/    /' "$TMP/out"
    FAILS=$((FAILS + 1))
  else
    has "the listing writes its file in the gate directory" "$(ls "$LF_GATE_DIR/steps.$G")" "^deferred$"
    kill -TERM "$G"
    wait "$G" 2>/dev/null
    if [ -n "$(listing)" ]; then
      echo "FAIL a stopped gate left the listing running: $(listing)"
      FAILS=$((FAILS + 1))
      # shellcheck disable=SC2046
      kill $(listing) 2>/dev/null
    else echo "ok   a gate stopped during the listing leaves none of its processes"; fi
    if ls -d "$LF_GATE_DIR"/steps.* >/dev/null 2>&1; then
      echo "FAIL a stopped gate left the files of its steps: $(ls -d "$LF_GATE_DIR"/steps.*)"
      FAILS=$((FAILS + 1))
    else echo "ok   nor the files of its steps"; fi
  fi
  git checkout -q main
else
  echo "skip the real passes: cargo-nextest is not installed"
fi

# The clean-up alone, with odd gate directories. The function is taken
# from the script and called in a subshell whose lock names this shell
# ($$ is the same in a subshell).
CLEAN="$TMP/clean.sh"
sed -n '/^clean_tmp() {$/,/^}$/p' "$GATE" >"$CLEAN"
has "the clean-up function is where the test expects it" "$(cat "$CLEAN")" "^clean_tmp() {$"
try_clean() { # GATE_DIR ("-" for unset), HAVE_LOCK, the pid in the lock (default: ours)
  (
    # shellcheck disable=SC1090
    . "$CLEAN"
    LOCK="$TMP/odd-lock"
    mkdir -p "$LOCK"
    echo "${3:-$$}" >"$LOCK/pid"
    HAVE_LOCK="$2"
    if [ "$1" = "-" ]; then unset GATE_DIR; else GATE_DIR="$1"; fi
    clean_tmp
  )
}
VICTIM="$TMP/odd/gd/target/tmp/victim"
odd() { # name, then try_clean's arguments: the victim must survive
  mkdir -p "$TMP/odd/gd/target/tmp"
  echo x >"$VICTIM"
  # From the gate directory, and with a target/tmp below wherever a wrong
  # path could land: a guard that is missing removes something.
  (cd "$TMP/odd/gd" && try_clean "${@:2}") 2>/dev/null
  if [ -f "$VICTIM" ]; then echo "ok   $1"; else
    echo "FAIL $1: the clean-up removed files"
    FAILS=$((FAILS + 1))
  fi
}
odd "no gate directory set: nothing is removed" - 1
odd "an empty gate directory: nothing is removed" "" 1
odd "a relative gate directory: nothing is removed" "." 1
odd "a relative name for the gate directory: nothing is removed" "../gd" 1
odd "a gate directory that does not resolve: nothing is removed" "/no/such/dir" 1
odd "the lock is not held: nothing is removed" "$TMP/odd/gd" 0
odd "the lock is another process's: nothing is removed" "$TMP/odd/gd" 1 1
# A name ending in a newline resolves, with the newline dropped, to the
# name of another directory: that one's target/tmp must survive.
mkdir -p "$TMP/odd/gd
/target/tmp"
odd "a gate directory whose name ends in a newline: the other directory is left alone" "$TMP/odd/gd
" 1
# The home directory and the root are never a gate directory.
mkdir -p "$TMP/odd/home/target/tmp"
echo x >"$TMP/odd/home/target/tmp/victim"
(HOME="$TMP/odd/home" try_clean "$TMP/odd/home" 1) 2>/dev/null
if [ -f "$TMP/odd/home/target/tmp/victim" ]; then echo "ok   the home directory as gate directory: nothing is removed"; else
  echo "FAIL the clean-up emptied target/tmp under the home directory"
  FAILS=$((FAILS + 1))
fi
# Read-only directories, as the server tests' cached fixtures are, are
# removed; what a link in one leads to is left as it is.
mkdir -p "$TMP/odd/ro/target/tmp/cached/a/b" "$TMP/odd/kept/sub"
echo x >"$TMP/odd/ro/target/tmp/cached/a/b/f"
echo x >"$TMP/odd/kept/sub/f"
ln -s "$TMP/odd/kept" "$TMP/odd/ro/target/tmp/cached/a/link"
chmod -R a-w "$TMP/odd/ro/target/tmp/cached/a" "$TMP/odd/kept"
try_clean "$TMP/odd/ro" 1
if [ -z "$(ls -A "$TMP/odd/ro/target/tmp")" ]; then echo "ok   read-only directories are removed"; else
  echo "FAIL the clean-up left read-only directories"
  FAILS=$((FAILS + 1))
fi
if [ -f "$TMP/odd/kept/sub/f" ] && [ -z "$(find "$TMP/odd/kept" -perm -u+w)" ]; then
  echo "ok   and what a link in one leads to is left as it is"
else
  echo "FAIL the clean-up followed a link"
  FAILS=$((FAILS + 1))
fi
chmod -R u+w "$TMP/odd"
out="$(try_clean / 1 2>&1)"
has "the root as gate directory is refused, and says so" "$out" "not cleaned"
# target is a link to somewhere else.
mkdir -p "$TMP/odd/linked2" "$TMP/odd/elsewhere2/tmp"
echo x >"$TMP/odd/elsewhere2/tmp/precious"
ln -s "$TMP/odd/elsewhere2" "$TMP/odd/linked2/target"
out="$(try_clean "$TMP/odd/linked2" 1 2>&1)"
if [ -f "$TMP/odd/elsewhere2/tmp/precious" ]; then
  has "a target that is a link elsewhere is left alone, and says so" "$out" "not cleaned"
else
  echo "FAIL the clean-up followed a linked target out of the gate directory"
  FAILS=$((FAILS + 1))
fi
# target/tmp is a link to somewhere else.
mkdir -p "$TMP/odd/linked/target" "$TMP/odd/elsewhere"
echo x >"$TMP/odd/elsewhere/precious"
ln -s "$TMP/odd/elsewhere" "$TMP/odd/linked/target/tmp"
try_clean "$TMP/odd/linked" 1 2>/dev/null
if [ -f "$TMP/odd/elsewhere/precious" ]; then
  echo "ok   a temp directory that is a link elsewhere is left alone"
else
  echo "FAIL the clean-up followed a link out of the gate directory"
  FAILS=$((FAILS + 1))
fi
mkdir -p "$TMP/odd/gd/target/tmp/.tmpX/deep" "$TMP/odd/outside"
echo x >"$VICTIM"
echo x >"$TMP/odd/outside/precious"
ln -s "$TMP/odd/outside" "$TMP/odd/gd/target/tmp/alink"
(cd / && try_clean "$TMP/odd/gd" 1)
if [ -d "$TMP/odd/gd/target/tmp" ] && [ -z "$(ls -A "$TMP/odd/gd/target/tmp")" ]; then
  echo "ok   with the lock held and a plain gate directory it empties target/tmp"
else
  echo "FAIL the clean-up did not empty its own target/tmp"
  FAILS=$((FAILS + 1))
fi
if [ -f "$TMP/odd/outside/precious" ]; then echo "ok   a link inside it is removed, not what it points to"; else
  echo "FAIL the clean-up followed a link inside target/tmp"
  FAILS=$((FAILS + 1))
fi

# A gate that cannot get the lock removes nothing: the holder is alive.
sleep 300 &
HOLDER=$!
mkdir -p "$LF_GATE_DIR/lock" "$LF_GATE_DIR/target/tmp"
echo "$HOLDER" >"$LF_GATE_DIR/lock/pid"
echo "pid $HOLDER, a test" >"$LF_GATE_DIR/lock/owner"
echo x >"$LF_GATE_DIR/target/tmp/in-use"
LF_GATE_WAIT_MIN=0 bash "$GATE" --stale-ok HEAD >"$TMP/out" 2>&1
check "a gate that finds the lock held gives up" 75 $? "$(cat "$TMP/out")" "^GATE BLOCKED .*lock"
if [ -f "$LF_GATE_DIR/target/tmp/in-use" ]; then echo "ok   and leaves the holder's temp directory alone"; else
  echo "FAIL a gate without the lock emptied target/tmp"
  FAILS=$((FAILS + 1))
fi
kill "$HOLDER" 2>/dev/null
wait "$HOLDER" 2>/dev/null
rm -rf "$LF_GATE_DIR/lock" "$LF_GATE_DIR/target/tmp/in-use"

# Blocked for disk: with the gate free, what tests left is cleared first
# and the disk measured again; the lock is given back.
mkdir -p "$LF_GATE_DIR/target/tmp/.tmpLEFT"
echo x >"$LF_GATE_DIR/target/tmp/.tmpLEFT/f"
LF_GATE_MIN_FREE_GB=100000000 bash "$GATE" --stale-ok HEAD >"$TMP/out" 2>&1
check "a gate with too little disk is blocked" 74 $? "$(cat "$TMP/out")" "^GATE BLOCKED .*disk"
if [ -z "$(ls -A "$LF_GATE_DIR/target/tmp")" ] && [ ! -e "$LF_GATE_DIR/lock" ]; then
  echo "ok   after clearing what tests left, and it gives the lock back"
else
  echo "FAIL blocked for disk: leftovers or the lock remain: $(ls -A "$LF_GATE_DIR/target/tmp" "$LF_GATE_DIR" 2>&1 | tr '\n' ' ')"
  FAILS=$((FAILS + 1))
fi
# The same with the gate held by a live process: nothing is cleared.
sleep 300 &
HOLDER=$!
mkdir -p "$LF_GATE_DIR/lock"
echo "$HOLDER" >"$LF_GATE_DIR/lock/pid"
echo x >"$LF_GATE_DIR/target/tmp/in-use"
LF_GATE_MIN_FREE_GB=100000000 bash "$GATE" --stale-ok HEAD >"$TMP/out" 2>&1
check "blocked for disk while another gate runs" 74 $? "$(cat "$TMP/out")" "^GATE BLOCKED .*disk"
if [ -f "$LF_GATE_DIR/target/tmp/in-use" ] && [ "$(cat "$LF_GATE_DIR/lock/pid")" = "$HOLDER" ]; then
  echo "ok   it leaves the holder's temp directory and lock alone"
else
  echo "FAIL blocked for disk: the holder's temp directory or lock was touched"
  FAILS=$((FAILS + 1))
fi
kill "$HOLDER" 2>/dev/null
wait "$HOLDER" 2>/dev/null
rm -rf "$LF_GATE_DIR/lock" "$LF_GATE_DIR/target/tmp/in-use"

# A lock nobody signed: its taker died between making it and writing its
# pid. Fresh, it is respected; a minute old, it is stale and is broken.
mkdir "$LF_GATE_DIR/lock"
LF_GATE_MIN_FREE_GB=100000000 bash "$GATE" --stale-ok HEAD >/dev/null 2>&1
if [ -d "$LF_GATE_DIR/lock" ]; then echo "ok   a fresh lock with no pid in it is left alone"; else
  echo "FAIL a fresh unsigned lock was removed"
  FAILS=$((FAILS + 1))
fi
touch -t 202001010000 "$LF_GATE_DIR/lock"
LF_GATE_MIN_FREE_GB=100000000 bash "$GATE" --stale-ok HEAD >"$TMP/out" 2>&1
if [ ! -e "$LF_GATE_DIR/lock" ]; then
  has "an old lock with no pid in it is stale and is removed" "$(cat "$TMP/out")" "removing a stale lock"
else
  echo "FAIL an old unsigned lock was not removed"
  FAILS=$((FAILS + 1))
fi

# The lock cannot be signed, as on a full disk (here: no file may hold a
# byte): another gate would take it for stale after a minute.
rm -rf "$LF_GATE_DIR/lock"
out="$(python3 -I -c 'import os, resource, signal, sys
signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
resource.setrlimit(resource.RLIMIT_FSIZE, (0, 0))
os.execvp(sys.argv[1], sys.argv[1:])' bash "$GATE" --stale-ok HEAD 2>&1)"
check "a lock that cannot be signed: no gate runs" 74 $? "$out" "^GATE BLOCKED .*: disk: the lock could not be written"
if [ ! -e "$LF_GATE_DIR/lock" ]; then echo "ok   and it is given back"; else
  echo "FAIL a lock that could not be signed was left behind"
  FAILS=$((FAILS + 1))
fi
rm -rf "$LF_GATE_DIR/lock"

# A run stopped while it waits for the lock takes nothing with it, and a
# run stopped just after taking the lock gives it back.
sleep 300 &
HOLDER=$!
mkdir -p "$LF_GATE_DIR/lock"
echo "$HOLDER" >"$LF_GATE_DIR/lock/pid"
LF_GATE_WAIT_MIN=5 bash "$GATE" --stale-ok HEAD >/dev/null 2>&1 &
WAITER=$!
sleep 2
kill "$WAITER" 2>/dev/null
wait "$WAITER" 2>/dev/null
if [ "$(cat "$LF_GATE_DIR/lock/pid" 2>/dev/null)" = "$HOLDER" ]; then
  echo "ok   a waiting run that is stopped leaves the holder's lock"
else
  echo "FAIL a stopped waiter removed another gate's lock"
  FAILS=$((FAILS + 1))
fi
kill "$HOLDER" 2>/dev/null
wait "$HOLDER" 2>/dev/null
rm -rf "$LF_GATE_DIR/lock"

t0=$(date +%s)
bash "$GATE" --status >"$TMP/out" 2>&1
check "--status answers" 0 $? "$(cat "$TMP/out")" "^gate: free"
if [ $(($(date +%s) - t0)) -le 2 ]; then echo "ok   and at once"; else
  echo "FAIL --status took more than two seconds"
  FAILS=$((FAILS + 1))
fi

# ---- the path check: a search that fails is not one that found nothing
PATHS="$(dirname "$GATE")/check-no-local-paths.sh"
out="$(bash "$PATHS" 2>&1)"
check "the path check passes a clean tree" 0 $? "$out" "^check-no-local-paths: ok$"
out="$(
  git() { [ "$1" != grep ] || return 128; command git "$@"; }
  export -f git
  bash "$PATHS" 2>&1
)"
check "the path check fails when git grep does" 1 $? "$out" "git grep failed"
out="$(
  git() { [ "$1" != grep ] || { echo "fatal: the reason" >&2; return 128; }; command git "$@"; }
  export -f git
  bash "$PATHS" 2>&1 >/dev/null
)"
check "... and shows on its error output what git said" 1 $? "$out" "^fatal: the reason$"
for n in 1 2; do # it searches twice
  out="$(
    export N="$n" SEEN="$TMP/greps.$n"
    git() {
      [ "$1" = grep ] || { command git "$@"; return; }
      echo x >>"$SEEN"
      [ "$(grep -c . "$SEEN")" != "$N" ] || return 128
      command git "$@"
    }
    export -f git
    bash "$PATHS" 2>&1
  )"
  check "the path check fails when only search $n of its two does" 1 $? "$out" "git grep failed"
done
# A tracked file that cannot be read, for root too: its directory is a link
# to itself.
mkdir loop && echo x >loop/f.txt && git add loop/f.txt
rm -r loop && ln -s loop loop
out="$(bash "$PATHS" 2>&1)"
check "the path check fails when a tracked file cannot be read, and names it" 1 $? "$out" "loop/f.txt"
rm loop && git rm -q --cached loop/f.txt
if [ "$(id -u)" -ne 0 ]; then
  echo x >shut.txt && git add shut.txt && chmod 000 shut.txt
  out="$(bash "$PATHS" 2>&1)"
  check "... the same for one without read permission" 1 $? "$out" "shut.txt"
  git rm -q -f shut.txt
fi
printf '/%s/someone/x\n' Users >p.txt && git add p.txt
out="$(bash "$PATHS" 2>&1)"
check "the path check finds a path" 1 $? "$out" "^p.txt:1:"
git rm -q -f p.txt

# ---- CDPATH of the caller's: `cd scripts` goes elsewhere, and says where
git checkout -q -f main
git checkout -q -b cdpath
cp "$GATE" scripts/gate.sh
git add . && git commit -q -m "the gate"
mkdir -p "$TMP/elsewhere/scripts"
for v in "$TMP/elsewhere" "$PWD" "."; do
  out="$(CDPATH="$v" bash scripts/gate.sh --plan HEAD 2>&1)"
  check "with CDPATH=${v#"$TMP/"} the gate still makes its plan" 0 $? "$out" "^gate: "
  hasnt "... and knows itself as the commit's" "$out" "not the commit's"
done
git checkout -q -f main
# The same in every script that asks a cd where it is.
(
  cd "$(dirname "$GATE")/.." || exit
  git grep -lE '\$\(cd ' -- '*.sh' '*.sh.in' | while IFS= read -r f; do
    awk '/CDPATH/ && !/^ *#/ { ok = 1 } /\$\(cd / && !ok { bad = 1 } END { exit !bad }' "$f" && echo "$f"
    echo "$f" >>"$TMP/cd.seen"
  done
) >"$TMP/cd.bad"
if [ ! -s "$TMP/cd.bad" ] && [ "$(grep -c . "$TMP/cd.seen")" -gt 20 ]; then echo "ok   no script of the repository goes by the caller's CDPATH"; else
  echo "FAIL these use cd in a command substitution with the caller's CDPATH: $(cat "$TMP/cd.bad")"
  FAILS=$((FAILS + 1))
fi

# ---- the real tree: every program the script and the nextest config name
# exists, so a rename fails here with its reason, not inside nextest.
ROOT="$(cd "$(dirname "$GATE")/.." && pwd)"
for t in server/tests/fuzz_qs server/tests/fuzz_canon server/tests/fuzz_oracle \
  daemon/tests/sb_import_differential; do
  if [ -f "$ROOT/crates/lanternfish-$t.rs" ]; then echo "ok   slow program $t exists"; else
    echo "FAIL the slow set names $t, which does not exist"
    FAILS=$((FAILS + 1))
  fi
done
# A program belongs to the package that its filter names before it.
pkg="(no package)"
for b in $(grep -oE '(package|binary)\(=[a-z0-9_-]+\)' "$ROOT/.config/nextest.toml" | tr -d '()'); do
  case "$b" in package=*) pkg="${b#package=}"; continue ;; esac
  b="${b#binary=}"
  if [ -f "$ROOT/crates/$pkg/tests/$b.rs" ]; then echo "ok   test program $b of $pkg exists"; else
    echo "FAIL .config/nextest.toml names $b, which is not a test program of $pkg"
    FAILS=$((FAILS + 1))
  fi
done

[ "$FAILS" -eq 0 ] || exit 1
