#!/usr/bin/env bash
# Tests of scripts/gate-linux.sh that need no docker (R57): the arguments,
# --plan, the pin and toolchain read from the commit, the verdict read
# from sample outputs and from the first real run's output
# (scripts/gate-linux-testdata/: guard.txt, tests.txt and env.txt of the
# run of 2026-12-07 on d704cae48, verbatim), and whole runs against a
# stand-in docker that writes sample outputs. It runs in a throwaway
# repository and gate directory.
# Started with TERM ignored (in the background of a shell that ignores
# it, under nohup, by a CI runner), this test and every gate it starts
# would inherit the ignore, which a shell cannot undo, and the TERM the
# test sends (and the gate's own, to a command past its limit) would do
# nothing: the test runs again with INT, TERM, HUP and QUIT at their
# defaults, and SIGPIPE and SIGXFSZ, which python ignores (the list of
# DFL in ops/install/install-test.sh).
if [ -z "${LF_TEST_TERM_DFL:-}" ]; then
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

HERE="$(cd "$(dirname "$0")" && pwd)"
SCRIPT="$HERE/gate-linux.sh"
ROOT="$(cd "$HERE/.." && pwd)"
DATA="$HERE/gate-linux-testdata"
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
lacks() { # name, output, extended pattern the output must not hold
  if grep -qE -- "$3" <<<"$2"; then
    echo "FAIL $1:"
    printf '%s\n' "$2" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  else
    echo "ok   $1"
  fi
}
fail() { # name: a failed check that is not a pattern
  echo "FAIL $1"
  FAILS=$((FAILS + 1))
}

# This test's runs must not inherit the caller's settings.
unset LF_DOCKER
export LF_GATE_DIR="$TMP/gate" LF_GATE_LINUX_MIN_FREE_GB=0
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid
export GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid

DIGEST="$(printf '0123456789abcdef%.0s' 1 2 3 4)"
PIN="rust:1.100.1-slim-trixie@sha256:$DIGEST"

# ---- the container side, read: the sources are touched first (H1)
first="$(grep -nE '^[a-z]' "$ROOT/ops/gate-linux/in-container.sh" | grep -v '^[0-9]*:set -u$' | grep -vE '^[0-9]*:(src|out)=' | head -1)"
check "in-container.sh touches the sources before anything else" 0 0 "$first" \
  'find "\$src" -path "\$src/.git" -prune -o -exec touch -h {} +'

# ---- a throwaway repository with the tier's files, a pin and a toolchain
git init -q -b main "$TMP/repo"
cd "$TMP/repo" || exit 1
mkdir -p ops/release ops/gate-linux
cp "$ROOT/ops/gate-linux/Dockerfile" "$ROOT/ops/gate-linux/in-container.sh" ops/gate-linux/
echo "$PIN" >ops/release/builder.digest
printf '[toolchain]\nchannel = "1.100.1"\ncomponents = ["rustfmt"]\n' >rust-toolchain.toml
echo committed >one.txt
git add . && git commit -q -m one
GOOD="$(git rev-parse HEAD)"
GOOD_TREE="$(git rev-parse "HEAD^{tree}")"

out="$(bash "$SCRIPT" --plan 2>&1)"
check "--plan answers" 0 $? "$out" "^gate-linux: $(git rev-parse --short=9 HEAD), one"
check "--plan names the pin of the commit" 0 0 "$out" "builder: $PIN (ops/release/builder.digest at "
check "--plan names the toolchain of the commit" 0 0 "$out" "toolchain: 1.100.1 (rust-toolchain.toml at "
check "--plan runs scm and daemon by default" 0 0 "$out" "cargo test --locked --offline -j 4 -p lanternfish-scm -p lanternfish-daemon --no-fail-fast (limit 60m)"
check "--plan names the guard test exactly" 0 0 "$out" "guard:   cargo test --locked --offline -p lanternfish-scm --lib -- --exact fetch::tests::expected_case_sensitive_host_is_case_sensitive (limit 15m)"
check "--plan exports with git archive" 0 0 "$out" "export:  git archive "
check "--plan builds to a local output" 0 0 "$out" "--output type=local,dest=$LF_GATE_DIR/linux/"
check "--plan passes the toolchain" 0 0 "$out" "--build-arg TOOLCHAIN=1.100.1 "
check "--plan quotes the packages argument" 0 0 "$out" "--build-arg 'PACKAGES=-p lanternfish-scm -p lanternfish-daemon' "
lacks "--plan pulls, pushes and tags nothing" "$out" " --push| -t | --tag | --load| --pull"
if [ -e "$LF_GATE_DIR/linux" ]; then
  fail "--plan made a run directory"
fi

out="$(bash "$SCRIPT" --plan --packages "-p lanternfish-core" 2>&1)"
check "--packages replaces the default" 0 $? "$out" "offline -j 4 -p lanternfish-core --no-fail-fast"
out="$(LF_GATE_LINUX_TESTS_TIMEOUT=90m LF_GATE_LINUX_JOBS=2 bash "$SCRIPT" --plan 2>&1)"
check "the limits and jobs come from the environment" 0 $? "$out" "-j 2 .* (limit 90m)"

for bad in "lanternfish-core" "-p" "-p lanternfish-core -x y" "-p Bad" '-p x;true' '-p $(id)'; do
  out="$(bash "$SCRIPT" --plan --packages "$bad" 2>&1)"
  check "--packages refuses: $bad" 2 $? "$out" "gate-linux: "
done
out="$(LF_GATE_LINUX_GUARD_TIMEOUT='10m;x' bash "$SCRIPT" --plan 2>&1)"
check "a time limit that is not one is refused" 2 $? "$out" "not a time limit"
for zero in 0 0m 00s; do
  out="$(LF_GATE_LINUX_TESTS_TIMEOUT=$zero bash "$SCRIPT" --plan 2>&1)"
  check "a time limit of $zero (no limit to timeout) is refused" 2 $? "$out" "a time limit of 0 is no limit"
done
out="$(bash "$SCRIPT" --bogus 2>&1)"
check "an unknown option is usage" 2 $? "$out" "gate-linux.sh"
out="$(bash "$SCRIPT" --plan HEAD HEAD 2>&1)"
check "two commits is usage" 2 $? "$out" "gate-linux.sh"
out="$(bash "$SCRIPT" --plan nosuch 2>&1)"
check "an unknown commit is exit 2" 2 $? "$out" "no such commit: nosuch"

# The gate directory and HOME.
out="$(env -u HOME -u LF_GATE_DIR bash "$SCRIPT" --plan 2>&1)"
check "HOME unset, and no LF_GATE_DIR, is exit 2" 2 $? "$out" "HOME is unset: set HOME or LF_GATE_DIR"
out="$(env -u HOME bash "$SCRIPT" --plan 2>&1)"
check "HOME unset with LF_GATE_DIR works" 0 $? "$out" "dest=$LF_GATE_DIR/linux/"
out="$(LF_GATE_DIR="$TMP/a,b" bash "$SCRIPT" --plan 2>&1)"
check "a comma in LF_GATE_DIR is refused" 2 $? "$out" "must not hold a comma"
out="$(cd ops && LF_GATE_DIR=rel bash "$SCRIPT" --plan 2>&1)"
check "a relative LF_GATE_DIR is made absolute" 0 $? "$out" "dest=$TMP/repo/ops/rel/linux/"
out="$(cd ops && bash "$SCRIPT" --plan 2>&1)"
check "--plan from a subdirectory" 0 $? "$out" "^gate-linux: "

# ---- the pin and the toolchain are read from the commit
echo "rust:latest" >ops/release/builder.digest
out="$(bash "$SCRIPT" --plan 2>&1)"
check "the pin is the commit's, not the working tree's" 0 $? "$out" "builder: $PIN "
git checkout -q ops/release/builder.digest

pin_case() { # name, content of the pin file (or "-" for no file), wanted pattern
  git checkout -q -B "pin" "$GOOD"
  if [ "$2" = - ]; then git rm -q ops/release/builder.digest; else printf '%s' "$2" >ops/release/builder.digest; fi
  git commit -q -a -m "pin: $1"
  out="$(bash "$SCRIPT" --plan 2>&1)"
  check "pin: $1 is exit 2" 2 $? "$out" "$3"
  git checkout -q main
}
pin_case "no pin file" - "has no ops/release/builder.digest"
pin_case "a tag without a digest" "rust:1.100.1-slim-trixie" "not one image reference pinned by digest"
pin_case "a short digest" "rust:1@sha256:abc" "not one image reference pinned by digest"
pin_case "an empty file" "" "not one image reference pinned by digest"
pin_case "two references" "$PIN
$PIN" "not one image reference pinned by digest"
pin_case "a reference with a shell word" "rust:1@sha256:$DIGEST;id" "not one image reference pinned by digest"
git checkout -q -B pin "$GOOD"
printf '  %s\n\n' "$PIN" >ops/release/builder.digest
git commit -q -a -m "pin with blanks"
out="$(bash "$SCRIPT" --plan 2>&1)"
check "blanks around the pin are trimmed" 0 $? "$out" "builder: $PIN ("
git checkout -q -B nodf "$GOOD"
git rm -q ops/gate-linux/Dockerfile && git commit -q -m "no Dockerfile"
out="$(bash "$SCRIPT" --plan 2>&1)"
check "a commit without the tier's Dockerfile is exit 2" 2 $? "$out" "has no ops/gate-linux/Dockerfile"
git checkout -q -B notc "$GOOD"
git rm -q rust-toolchain.toml && git commit -q -m "no toolchain"
out="$(bash "$SCRIPT" --plan 2>&1)"
check "a commit without rust-toolchain.toml is exit 2" 2 $? "$out" "has no channel in rust-toolchain.toml"
git checkout -q -B badtc "$GOOD"
printf '[toolchain]\nchannel = "1.1 $(id)"\n' >rust-toolchain.toml && git commit -q -a -m "bad toolchain"
out="$(bash "$SCRIPT" --plan 2>&1)"
check "a channel with odd characters is exit 2" 2 $? "$out" "has no channel in rust-toolchain.toml"
git checkout -q main

# ---- the verdict, from sample outputs
GUARD="fetch::tests::expected_case_sensitive_host_is_case_sensitive"
TREE=4b825dc642cb6eb9a060e54bf8d69288fbee4904
sample() { # dir: the outputs of a passing run
  rm -rf "$1"
  mkdir -p "$1/out"
  echo 0123456789abcdef0123456789abcdef01234567 >"$1/commit"
  echo r1 >"$1/run_id"
  echo "$TREE" >"$1/tree"
  echo "-p lanternfish-scm -p lanternfish-daemon" >"$1/packages"
  cat >"$1/out/env.txt" <<EOF
run_id=r1
tree=$TREE
git=git version 2.47.3
fs_tmp=overlayfs
fs_target=overlayfs
df_tmp=overlay 474095688 31071340 418868140 7% /
df_target=overlay 474095688 31071340 418868140 7% /home/lf/target
uid=1000
arch=aarch64
case_tmp=2
case_target=2
expect_case_sensitive=1
timeout=/usr/bin/timeout
kill_binary=none
packages=-p lanternfish-scm -p lanternfish-daemon
guard_timeout=15m
tests_timeout=60m
EOF
  cat >"$1/out/guard.txt" <<EOF
   Compiling lanternfish-scm v0.1.0 (/home/lf/src/crates/lanternfish-scm)
    Finished \`test\` profile [unoptimized] target(s) in 0.20s
     Running unittests src/lib.rs (/home/lf/target/debug/deps/lanternfish_scm-0)

running 1 test
test $GUARD ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 612 filtered out; finished in 0.05s

EOF
  cat >"$1/out/tests.txt" <<'EOF'
   Compiling lanternfish-scm v0.1.0 (/home/lf/src/crates/lanternfish-scm)
   Compiling lanternfish-daemon v0.1.0 (/home/lf/src/crates/lanternfish-daemon)
    Finished `test` profile [unoptimized] target(s) in 9.00s
     Running unittests src/lib.rs (/home/lf/target/debug/deps/lanternfish_scm-0)

running 3 tests
test a::one ... ok
test a::two ... ok
test a::three ... ignored

test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 1.00s

     Running tests/x.rs (/home/lf/target/debug/deps/x-0)

running 1 test
test four ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s

EOF
  printf 'guard=0\nguard_lines=0\ntests=0\ntests_lines=0\nend=1\n' >"$1/out/status.txt"
  seal "$1"
}
real() { # dir: the first real run's outputs, made this run's
  rm -rf "$1"
  mkdir -p "$1/out"
  echo d704cae48827c467cfcb5ec43066d1a4eb608da7 >"$1/commit"
  sed -n 's/^run_id=//p' "$DATA/env.txt" >"$1/run_id"
  echo "$TREE" >"$1/tree"
  sed -n 's/^packages=//p' "$DATA/env.txt" >"$1/packages"
  # The first run predates the tree key.
  { cat "$DATA/env.txt"; echo "tree=$TREE"; } >"$1/out/env.txt"
  gzip -dc "$DATA/guard.txt.gz" >"$1/out/guard.txt"
  gzip -dc "$DATA/tests.txt.gz" >"$1/out/tests.txt"
  printf 'guard=0\nguard_lines=0\ntests=0\ntests_lines=0\nend=1\n' >"$1/out/status.txt"
  seal "$1"
}
set_kv() { # file, key, value
  sed -i.bak "s|^$2=.*|$2=$3|" "$1" && rm -f "$1.bak"
}
seal() { # dir: the line counts status.txt records, as the container writes them
  local k
  for k in guard tests; do
    [ -f "$1/out/$k.txt" ] && set_kv "$1/out/status.txt" "${k}_lines" "$(wc -l <"$1/out/$k.txt" | tr -d ' ')"
  done
}
edit() { # file, sed program
  sed -i.bak "$2" "$1" && rm -f "$1.bak"
}
# The verdict, after the edits of a case; status.txt's line counts follow
# the edits unless NOSEAL is set.
verdict() {
  [ -n "${NOSEAL:-}" ] || seal "$S"
  bash "$SCRIPT" --verdict "$S" 2>&1
}
S="$TMP/sample"

sample "$S"
out="$(verdict)"
check "verdict: a passing run" 0 $? "$out" "^LINUX PASS 012345678 \[scm, daemon; git 2.47.3; overlayfs; uid 1000\] (.*, log $S/log)$"
check "verdict: the counts" 0 0 "$out" "^  tests: 3 passed, 0 failed, 1 ignored (2 test programs)$"

sample "$S"
set_kv "$S/out/env.txt" fs_target ext4
out="$(verdict)"
check "verdict: two filesystems are both named" 0 $? "$out" "; overlayfs, target ext4; uid 1000\]"

sample "$S"
cat >>"$S/out/tests.txt" <<'EOF'
     Running tests/y.rs (/home/lf/target/debug/deps/y-0)

running 2 tests
test five ... ok
test six ... FAILED

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s

EOF
set_kv "$S/out/status.txt" tests 101
out="$(verdict)"
check "verdict: a failed test" 1 $? "$out" "^LINUX FAIL 012345678: the tests failed (exit 101); 1 failed; FAILED on 1 lines \[scm, daemon\]"
check "verdict: the failed test is named" 1 1 "$out" "^  test six ... FAILED$"

# Found on the first real run: a FAILED line with exit 0 and clean counts
# was a pass.
sample "$S"
edit "$S/out/tests.txt" 's/^test a::two \.\.\. ok$/test a::two ... FAILED/'
out="$(verdict)"
check "verdict: a FAILED line alone is a failure" 1 $? "$out" "^LINUX FAIL 012345678: FAILED on 1 lines \[scm, daemon\]"

sample "$S"
set_kv "$S/out/status.txt" tests 101
out="$(verdict)"
check "verdict: a failing exit with passing counts is a failure" 1 $? "$out" "^LINUX FAIL .*the tests failed (exit 101)"

sample "$S"
set_kv "$S/out/status.txt" tests 124
out="$(verdict)"
check "verdict: a timeout" 1 $? "$out" "^LINUX FAIL .*the tests timed out (limit 60m)"
set_kv "$S/out/status.txt" tests 137
out="$(verdict)"
check "verdict: a kill (the limit's, or for memory)" 1 $? "$out" "^LINUX FAIL .*the tests: killed (by the time limit 60m, or for memory)"
set_kv "$S/out/status.txt" tests 127
out="$(verdict)"
check "verdict: a command that could not start" 1 $? "$out" "^LINUX FAIL .*the tests could not be started (exit 127)"
sample "$S"
set_kv "$S/out/status.txt" guard 124
out="$(verdict)"
check "verdict: a guard timeout" 1 $? "$out" "^LINUX FAIL .*the guard timed out (limit 15m)"

sample "$S"
edit "$S/out/tests.txt" 's/^test result: ok\. [0-9]* passed/test result: ok. 0 passed/'
out="$(verdict)"
check "verdict: zero tests passed" 1 $? "$out" "^LINUX FAIL .*0 tests passed"

sample "$S"
printf 'error[E0425]: cannot find value `x` in this scope\nerror: could not compile `lanternfish-scm`\n' >"$S/out/tests.txt"
set_kv "$S/out/status.txt" tests 101
out="$(verdict)"
check "verdict: no test results" 1 $? "$out" "^LINUX FAIL .*no test results in tests.txt"

sample "$S"
cat >"$S/out/guard.txt" <<'EOF'
   Compiling lanternfish-scm v0.1.0 (/home/lf/src/crates/lanternfish-scm)
running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 613 filtered out; finished in 0.00s

EOF
out="$(verdict)"
check "verdict: a guard filter that matched nothing" 1 $? "$out" "^LINUX FAIL .*the guard filter ran 0 passing and 0 failing tests"

sample "$S"
edit "$S/out/guard.txt" "s/^test $GUARD .*/test other ... ok/"
out="$(verdict)"
check "verdict: one test, but not the guard" 1 $? "$out" "^LINUX FAIL .*the guard test's own line is not in guard.txt"

sample "$S"
edit "$S/out/guard.txt" "s/^test $GUARD .*/test $GUARD ... FAILED/; s/^test result: ok\. 1 passed; 0 failed/test result: FAILED. 0 passed; 1 failed/"
set_kv "$S/out/status.txt" guard 101
out="$(verdict)"
check "verdict: a failed guard" 1 $? "$out" "^LINUX FAIL .*the guard failed (exit 101)"

sample "$S"
set_kv "$S/out/env.txt" uid 0
out="$(verdict)"
check "verdict: tests as root" 1 $? "$out" "^LINUX FAIL .*the tests ran as root (uid 0)"
set_kv "$S/out/env.txt" uid 00
out="$(verdict)"
check "verdict: tests as root, written 00" 1 $? "$out" "^LINUX FAIL .*the tests ran as root (uid 00)"

sample "$S"
set_kv "$S/out/env.txt" case_tmp 1
out="$(verdict)"
check "verdict: a temp directory that folds case" 1 $? "$out" "^LINUX FAIL .*the temp directory's filesystem folds case (case_tmp=1)"

sample "$S"
set_kv "$S/out/env.txt" case_target error
out="$(verdict)"
check "verdict: a case probe that failed" 1 $? "$out" "^LINUX FAIL .*the target directory's filesystem folds case (case_target=error)"

sample "$S"
set_kv "$S/out/env.txt" expect_case_sensitive ""
out="$(verdict)"
check "verdict: the guard's variable unset" 1 $? "$out" "^LINUX FAIL .*LF_EXPECT_CASE_SENSITIVE was not 1"

sample "$S"
set_kv "$S/out/env.txt" kill_binary /usr/bin/kill
out="$(verdict)"
check "verdict: a kill binary in the image" 1 $? "$out" "^LINUX FAIL .*a kill binary is in the image (/usr/bin/kill)"

sample "$S"
edit "$S/out/status.txt" '/^end=/d'
out="$(verdict)"
check "verdict: a test step that did not finish" 1 $? "$out" "^LINUX FAIL .*the test step did not finish"

sample "$S"
edit "$S/out/status.txt" '/^tests=/d'
out="$(verdict)"
check "verdict: no exit status for the tests" 1 $? "$out" "^LINUX FAIL .*the tests did not run (no exit status)"

sample "$S"
echo "tests=101" >>"$S/out/status.txt"
out="$(verdict)"
check "verdict: a key twice in status.txt (the first passing)" 1 $? "$out" "^LINUX FAIL .*status.txt has tests 2 times, not once"

sample "$S"
echo "note=1" >>"$S/out/status.txt"
out="$(verdict)"
check "verdict: an unknown key in status.txt" 1 $? "$out" "^LINUX FAIL .*status.txt has lines of unknown keys"

sample "$S"
rm "$S/out/tests.txt"
out="$(verdict)"
check "verdict: a missing output file" 1 $? "$out" "^LINUX FAIL .*no tests.txt in the output"

sample "$S"
echo r0 >"$S/run_id"
out="$(verdict)"
check "verdict: another run's output" 1 $? "$out" "^LINUX FAIL .*the output is not this run's"
rm "$S/run_id"
out="$(verdict)"
check "verdict: no run_id recorded is a failure" 1 $? "$out" "^LINUX FAIL .*no run_id recorded for the run"

# H1: the output must come from this commit's sources, rebuilt.
sample "$S"
echo 0000000000000000000000000000000000000000 >"$S/tree"
out="$(verdict)"
check "verdict: another source tree" 1 $? "$out" "^LINUX FAIL .*the tests ran on another source tree (tree differs)"
rm "$S/tree"
out="$(verdict)"
check "verdict: no tree recorded is a failure" 1 $? "$out" "^LINUX FAIL .*no tree recorded for the commit"
sample "$S"
edit "$S/out/tests.txt" '/Compiling lanternfish-daemon/d'
out="$(verdict)"
check "verdict: a package the tests did not compile (stale binaries)" 1 $? "$out" \
  "^LINUX FAIL 012345678: the tests were not built from this export (no Compiling lanternfish-daemon) \["
sample "$S"
edit "$S/out/guard.txt" '/Compiling/d'
out="$(verdict)"
check "verdict: a guard that did not compile scm" 1 $? "$out" \
  "^LINUX FAIL .*the guard was not built from this export (no Compiling lanternfish-scm)"
sample "$S"
set_kv "$S/out/env.txt" packages "-p lanternfish-core"
out="$(verdict)"
check "verdict: Compiling is wanted for the packages asked for" 1 $? "$out" \
  "^LINUX FAIL .*no Compiling lanternfish-core"

# M2: holes behind an exit of 0.
sample "$S"
NOSEAL=1
edit "$S/out/tests.txt" '$d'
out="$(verdict)"
check "verdict: an output cut after it was written" 1 $? "$out" "^LINUX FAIL .*tests.txt is not the output the run wrote (lines)"
unset NOSEAL
sample "$S"
edit "$S/out/tests.txt" 's/^test a::two \.\.\. ok$/test a::two ... FAILED\r/'
out="$(verdict)"
check "verdict: FAILED with a carriage return" 1 $? "$out" "^LINUX FAIL 012345678: FAILED on 1 lines \["
sample "$S"
edit "$S/out/tests.txt" 's/^test a::two \.\.\. ok$/test a::two ... {"event":"x"}\
FAILED/'
out="$(verdict)"
check "verdict: FAILED alone after interleaved output" 1 $? "$out" "^LINUX FAIL 012345678: FAILED on 1 lines \["
sample "$S"
echo 'error: test failed, to rerun pass `-p lanternfish-scm --lib`' >>"$S/out/tests.txt"
out="$(verdict)"
check "verdict: cargo's test-failed line" 1 $? "$out" "^LINUX FAIL 012345678: cargo error lines: 1 \["
sample "$S"
echo 'error: could not compile `lanternfish-daemon` (test "x") due to 1 previous error' >>"$S/out/tests.txt"
out="$(verdict)"
check "verdict: cargo's could-not-compile line" 1 $? "$out" "^LINUX FAIL 012345678: cargo error lines: 1 \["
sample "$S"
printf 'error: failed to push some refs to x\nerror: pathspec did not match\n' >>"$S/out/tests.txt"
out="$(verdict)"
check "verdict: git's own error lines in test output are not cargo's" 0 $? "$out" "^LINUX PASS "
sample "$S"
edit "$S/out/tests.txt" '/finished in 0.10s/d'
out="$(verdict)"
check "verdict: a program that started and gave no result" 1 $? "$out" \
  "^LINUX FAIL 012345678: 2 test programs started but 1 reported a result \["

# M4 and the re-read's M-b: a failure is a full disk (74) only on evidence
# about the machine; the words alone are not.
sample "$S"
echo "Error: No space left on device (os error 28)" >>"$S/out/tests.txt"
out="$(verdict)"
check "verdict: ENOSPC in a passing run's output changes nothing" 0 $? "$out" "^LINUX PASS "
set_kv "$S/out/status.txt" tests 101
out="$(verdict)"
check "verdict: a failure whose output holds the words, df with room, is FAIL" 1 $? "$out" \
  "^LINUX FAIL 012345678: the tests failed (exit 101); the output also says No space left on device, but df had room"
set_kv "$S/out/env.txt" df_target "overlay 474095688 473000000 1095688 100% /home/lf/target"
out="$(verdict)"
check "verdict: ... with the target's df under 2 GB free, a full disk" 74 $? "$out" \
  "^LINUX BLOCKED 012345678: disk: a disk filled up in the container (No space left on device; df_target 1095688 KB free ); then: the tests failed (exit 101)"
# The last read's L2: judged on the reading after the steps.
echo "df_target_end=overlay 474095688 31071340 418868140 7% /home/lf/target" >>"$S/out/env.txt"
out="$(verdict)"
check "verdict: low df before the tests but room after them is FAIL" 1 $? "$out" \
  "^LINUX FAIL 012345678: the tests failed (exit 101); the output also says No space left on device"
set_kv "$S/out/env.txt" df_target overlay\ 474095688\ 31071340\ 418868140\ 7%\ /home/lf/target
set_kv "$S/out/env.txt" df_target_end "overlay 474095688 473000000 900000 100% /home/lf/target"
# A match in tests.txt must survive a guard log larger than a pipe buffer.
awk 'BEGIN { for (i = 0; i < 32768; i++) print "ordinary guard output" }' >>"$S/out/guard.txt"
out="$(verdict)"
check "verdict: room before the tests, under 2 GB after them, a full disk" 74 $? "$out" \
  "^LINUX BLOCKED 012345678: disk: .*(No space left on device; df_target_end 900000 KB free )"
sample "$S"
echo "warning: could not write /home/lf/target/x: No space left on device (os error 28)" >>"$S/out/tests.txt"
set_kv "$S/out/status.txt" tests 101
out="$(verdict)"
check "verdict: a warning: line is not cargo's own report of a full disk" 1 $? "$out" \
  "^LINUX FAIL 012345678: the tests failed (exit 101); the output also says"
sample "$S"
cat >>"$S/out/tests.txt" <<'EOF'
error: failed to write /home/lf/target/debug/deps/x: No space left on device (os error 28)
error: could not compile `lanternfish-daemon` (test "x") due to 1 previous error
EOF
set_kv "$S/out/status.txt" tests 101
out="$(verdict)"
check "verdict: cargo's own ENOSPC error and no FAILED line, a full disk" 74 $? "$out" \
  "^LINUX BLOCKED 012345678: disk: .*(No space left on device; cargo reports it); then: the tests failed (exit 101)"
edit "$S/out/tests.txt" 's/^test a::two \.\.\. ok$/test a::two ... FAILED/'
out="$(verdict)"
check "verdict: ... but with a FAILED test line, a failure" 1 $? "$out" \
  "^LINUX FAIL 012345678: .*FAILED on 1 lines.*the output also says No space left on device"
# The re-read's constructed case: tests=101 plus the line.
sample "$S"
echo "No space left on device" >>"$S/out/tests.txt"
set_kv "$S/out/status.txt" tests 101
out="$(verdict)"
check "verdict: tests=101 and the bare line is FAIL 1" 1 $? "$out" "^LINUX FAIL 012345678: the tests failed (exit 101); the output also says"

# The re-read's L-a: the packages the host asked for.
sample "$S"
rm "$S/packages"
out="$(verdict)"
check "verdict: no packages recorded is a failure" 1 $? "$out" "^LINUX FAIL .*no packages recorded for the run"
sample "$S"
set_kv "$S/out/env.txt" packages ""
out="$(verdict)"
check "verdict: empty packages in env.txt is a failure" 1 $? "$out" "^LINUX FAIL .*the tests ran other packages than asked (env.txt: )"
sample "$S"
echo "-p lanternfish-scm" >"$S/packages"
out="$(verdict)"
check "verdict: other packages than asked is a failure" 1 $? "$out" "^LINUX FAIL .*the tests ran other packages than asked"

sample "$S"
set_kv "$S/out/env.txt" uid 0
set_kv "$S/out/env.txt" case_tmp 1
out="$(verdict)"
check "verdict: every reason is named" 1 $? "$out" "root (uid 0); the temp directory's"

out="$(bash "$SCRIPT" --verdict "$TMP/nosuch" 2>&1)"
check "verdict: no such run directory is exit 2" 2 $? "$out" "no such run directory"
sample "$S"
out="$(env -u HOME -u LF_GATE_DIR bash "$SCRIPT" --verdict "$S" 2>&1)"
check "verdict: needs no HOME" 0 $? "$out" "^LINUX PASS "

# ---- the verdict on the first real run's output (scripts/gate-linux-testdata)
real "$S"
out="$(verdict)"
check "real: the first run's output passes" 0 $? "$out" \
  "^LINUX PASS d704cae48 \[scm, daemon; git 2.47.3; overlayfs; uid 1000\]"
check "real: its counts" 0 0 "$out" "^  tests: 1111 passed, 0 failed, 7 ignored (62 test programs)$"
real "$S"
edit "$S/out/tests.txt" 's/^test reconcile::tests::sigkill_mid_reconcile_converges \.\.\. ok$/test reconcile::tests::sigkill_mid_reconcile_converges ... FAILED/'
out="$(verdict)"
check "real: one test line edited to FAILED" 1 $? "$out" "^LINUX FAIL d704cae48: FAILED on 1 lines \["
real "$S"
head -1200 "$S/out/tests.txt" >"$S/t" && mv "$S/t" "$S/out/tests.txt"
out="$(verdict)"
check "real: cut short (a crash mid-run, the lines counted)" 1 $? "$out" "^LINUX FAIL .*test programs started but .* reported a result"
real "$S"
NOSEAL=1
head -1200 "$S/out/tests.txt" >"$S/t" && mv "$S/t" "$S/out/tests.txt"
out="$(verdict)"
check "real: cut short after it was written" 1 $? "$out" "^LINUX FAIL .*tests.txt is not the output the run wrote (lines)"
unset NOSEAL
real "$S"
n="$(grep -n '^test result: ' "$S/out/tests.txt" | sed -n '30p' | cut -d: -f1)"
edit "$S/out/tests.txt" "${n}d"
printf 'error: test failed, to rerun pass `-p lanternfish-daemon --test pipeline_bin`\n\nCaused by:\n  process didn'"'"'t exit successfully (signal: 11, SIGSEGV: invalid memory reference)\n' >>"$S/out/tests.txt"
out="$(verdict)"
check "real: a crashed program with exit 0" 1 $? "$out" "^LINUX FAIL d704cae48: 62 test programs started but 61 reported a result; cargo error lines: 1 \["
real "$S"
edit "$S/out/tests.txt" '/Compiling lanternfish-daemon/d'
out="$(verdict)"
check "real: without its Compiling line (a stale build)" 1 $? "$out" \
  "^LINUX FAIL d704cae48: the tests were not built from this export (no Compiling lanternfish-daemon) \["

# ---- whole runs, against a stand-in docker
FAKE="$TMP/docker"
cat >"$FAKE" <<'EOF'
#!/usr/bin/env bash
# A stand-in for docker: answers the checks, and for `buildx build` records
# the context it was given and writes the sample outputs, with this run's
# run_id and the tree the script recorded.
# FAKE_GONE names a file: once it exists the daemon is gone (a Docker
# restart): `info` fails, or with FAKE_GONE_HANG never answers.
gone() { [ -n "${FAKE_GONE:-}" ] && [ -e "$FAKE_GONE" ]; }
case "$1 ${2:-}" in
  "info "*)
    if gone; then
      [ -z "${FAKE_GONE_HANG:-}" ] || exec sleep 600
      exit 1
    fi
    exit "${FAKE_INFO_RC:-0}"
    ;;
  "buildx version") exit 0 ;;
  "buildx inspect") echo "Driver: fake"; exit 0 ;;
  "image inspect") exit 1 ;;
  "system df")
    if gone; then
      [ -z "${FAKE_GONE_HANG:-}" ] || exec sleep 600
      echo "Cannot connect to the Docker daemon at unix:///fake.sock. Is the docker daemon running?" >&2
      exit 1
    fi
    echo "TYPE  TOTAL  SIZE (fake)"
    exit 0
    ;;
  "buildx build") ;;
  *) echo "fake docker: unexpected: $*" >&2; exit 3 ;;
esac
echo "build: $*" >>"$FAKE_LOG"
shift 2
dest="" ctx="" run_id="" packages=""
while [ $# -gt 0 ]; do
  case "$1" in
    --output) dest="${2#type=local,dest=}"; shift ;;
    --build-arg)
      case "$2" in
        RUN_ID=*) run_id="${2#RUN_ID=}" ;;
        PACKAGES=*) packages="${2#PACKAGES=}" ;;
      esac
      shift
      ;;
    -f) shift ;;
    --*) ;;
    *) ctx="$1" ;;
  esac
  shift
done
{
  [ -e "$ctx/.git" ] && echo "context has .git"
  [ -e "$ctx/dirty.txt" ] && echo "context has dirty.txt"
  [ -f "$ctx/one.txt" ] && echo "context one.txt: $(cat "$ctx/one.txt")"
  [ -f "$ctx/ops/gate-linux/Dockerfile" ] && echo "context has the Dockerfile"
} >>"$FAKE_LOG"
if [ -n "${FAKE_SLEEP:-}" ]; then exec sleep "$FAKE_SLEEP"; fi
if [ -n "${FAKE_GONE:-}" ]; then
  : >"$FAKE_GONE"
  echo "#16 41.2 Compiling serde v1.0.229"
  [ -z "${FAKE_GONE_SAYS:-}" ] || echo "ERROR: failed to solve: rpc error: code = Unavailable desc = error reading from server: EOF"
  exit 1
fi
if [ -n "${FAKE_ENOSPC:-}" ]; then echo "ERROR: write /var/lib/docker/x: no space left on device"; exit 1; fi
cp "$FAKE_SAMPLE"/out/*.txt "$dest"/
tree="$(cat "$dest/../tree")"
if [ -z "${FAKE_KEEP_RUN_ID:-}" ]; then
  sed "s/^run_id=.*/run_id=$run_id/; s/^tree=.*/tree=$tree/; s/^packages=.*/packages=$packages/" "$FAKE_SAMPLE/out/env.txt" >"$dest/env.txt"
else
  sed "s/^tree=.*/tree=$tree/; s/^packages=.*/packages=$packages/" "$FAKE_SAMPLE/out/env.txt" >"$dest/env.txt"
fi
exit "${FAKE_BUILD_RC:-0}"
EOF
chmod +x "$FAKE"
export FAKE_LOG="$TMP/fake.log" FAKE_SAMPLE="$S"
sample "$S"

out="$(LF_DOCKER="$TMP/nodocker" bash "$SCRIPT" 2>&1)"
check "run: docker missing is exit 2" 2 $? "$out" "docker not found"
out="$(LF_DOCKER="$FAKE" FAKE_INFO_RC=1 bash "$SCRIPT" 2>&1)"
check "run: a docker daemon that does not answer is exit 2" 2 $? "$out" "docker daemon does not answer"
out="$(LF_DOCKER="$FAKE" LF_GATE_LINUX_MIN_FREE_GB=999999999 bash "$SCRIPT" 2>&1)"
check "run: too little disk is exit 74" 74 $? "$out" "^LINUX BLOCKED $(git rev-parse --short=9 HEAD): disk: "
if [ -n "$(ls "$LF_GATE_DIR/linux" 2>/dev/null)" ]; then
  fail "a blocked run made a run directory"
fi

# Uncommitted work is never tested.
echo changed >one.txt
echo dirty >dirty.txt
: >"$FAKE_LOG"
out="$(LF_DOCKER="$FAKE" bash "$SCRIPT" 2>&1)"
check "run: a pass" 0 $? "$out" "^LINUX PASS $(git rev-parse --short=9 HEAD) \[scm, daemon; git 2.47.3; overlayfs; uid 1000\]"
fake="$(cat "$FAKE_LOG")"
check "run: the export is the commit" 0 0 "$fake" "^context one.txt: committed$"
check "run: the export carries the tier's Dockerfile" 0 0 "$fake" "^context has the Dockerfile$"
lacks "run: no uncommitted file is exported" "$fake" "dirty.txt"
lacks "run: no .git is exported" "$fake" "context has .git"
check "run: the pin reaches the build" 0 0 "$fake" "--build-arg BUILDER=$PIN "
check "run: the toolchain reaches the build" 0 0 "$fake" "--build-arg TOOLCHAIN=1.100.1 "
lacks "run: the build pushes, tags, loads and pulls nothing" "$fake" " --push| -t | --tag | --load| --pull"
RUN_DIR="$(ls -d "$LF_GATE_DIR"/linux/*/ | head -1)"
RUN_DIR="${RUN_DIR%/}"
check "run: the commit's tree is recorded" 0 0 "$(cat "$RUN_DIR/tree")" "^$GOOD_TREE$"
check "run: the packages asked for are recorded" 0 0 "$(cat "$RUN_DIR/packages")" "^-p lanternfish-scm -p lanternfish-daemon$"
log="$(cat "$RUN_DIR/log")"
check "run: the log has docker's disk use before and after" 0 0 "$(grep -c 'docker system df' <<<"$log")" "^2$"
check "run: the log says whether the builder image was local" 0 0 "$log" "== builder image: not present locally"
check "run: the verdict is kept" 0 0 "$(cat "$RUN_DIR/verdict")" "^LINUX PASS "
if [ -e "$RUN_DIR/src" ]; then
  fail "run: the export was left behind"
fi
if [ -e "$LF_GATE_DIR/lock" ] || [ -e "$LF_GATE_DIR/target" ] || [ -e "$LF_GATE_DIR/wt" ]; then
  fail "run: the merge gate's lock, cache or worktree was touched"
fi
git checkout -q one.txt
rm -f dirty.txt

# M1: from a subdirectory, the whole commit is exported.
: >"$FAKE_LOG"
out="$(cd ops/release && LF_DOCKER="$FAKE" bash "$SCRIPT" 2>&1)"
check "run: from a subdirectory" 0 $? "$out" "^LINUX PASS "
fake="$(cat "$FAKE_LOG")"
check "run: ... exports the whole commit" 0 0 "$fake" "^context one.txt: committed$"
check "run: ... with the tier's Dockerfile" 0 0 "$fake" "^context has the Dockerfile$"

out="$(LF_DOCKER="$FAKE" FAKE_BUILD_RC=1 bash "$SCRIPT" 2>&1)"
check "run: a failed build is a failure" 1 $? "$out" "^LINUX FAIL .*the image build failed before the tests could report (exit 1)"
out="$(LF_DOCKER="$FAKE" FAKE_ENOSPC=1 bash "$SCRIPT" 2>&1)"
check "run: a build that ran out of space is exit 74" 74 $? "$out" "^LINUX BLOCKED .*: disk: the build ran out of space"
out="$(LF_DOCKER="$FAKE" FAKE_KEEP_RUN_ID=1 bash "$SCRIPT" 2>&1)"
check "run: an old output is not this run's" 1 $? "$out" "^LINUX FAIL .*the output is not this run's"
set_kv "$S/out/status.txt" tests 124
out="$(LF_DOCKER="$FAKE" bash "$SCRIPT" 2>&1)"
check "run: a timeout fails the run" 1 $? "$out" "^LINUX FAIL .*the tests timed out"
sample "$S"
out="$(LF_DOCKER="$FAKE" bash "$SCRIPT" --packages "-p lanternfish-scm" 2>&1)"
check "run: --packages reaches the build" 0 $? "$out" "^LINUX PASS "
check "run: ... as one build argument" 0 0 "$(grep '^build:' "$FAKE_LOG" | tail -1)" "--build-arg PACKAGES=-p lanternfish-scm "

# A Docker restart mid-run (Docker Desktop restarts its VM, e.g. when
# Rosetta is switched on): an environment failure, exit 2, never a test
# failure; the export removed; the next run works with no clean-up.
rm -rf "$LF_GATE_DIR/linux"
out="$(LF_DOCKER="$FAKE" FAKE_GONE="$TMP/gone1" bash "$SCRIPT" 2>&1)"
check "run: the daemon gone after a failed build is exit 2" 2 $? "$out" \
  "^LINUX ERROR $(git rev-parse --short=9 HEAD): docker went away during the run; run it again (exit 1)"
lacks "run: ... and not a test failure" "$out" "LINUX FAIL"
[ -z "$(ls -d "$LF_GATE_DIR"/linux/*/src 2>/dev/null)" ] || fail "run: a Docker restart left the export behind"
check "run: ... the verdict file says so" 0 0 "$(cat "$LF_GATE_DIR"/linux/*/verdict)" "^LINUX ERROR "
GONE_DIR="$(ls -d "$LF_GATE_DIR"/linux/*/ | head -1)"
out="$(bash "$SCRIPT" --verdict "$GONE_DIR" 2>&1)"
check "verdict: re-reading a docker-went-away run says ERROR, exit 2" 2 $? "$out" \
  "^LINUX ERROR .*: docker went away during the run; run it again (build exit 1)"
out="$(LF_DOCKER="$FAKE" FAKE_GONE="$TMP/gone2" FAKE_GONE_SAYS=1 FAKE_GONE_HANG=1 LF_GATE_LINUX_DOCKER_WAIT=2 bash "$SCRIPT" 2>&1)"
check "run: a daemon that hangs after the build: exit 2, not a hang" 2 $? "$out" "^LINUX ERROR .*docker went away during the run"
rm -f "$TMP/gone1" "$TMP/gone2"
out="$(LF_DOCKER="$FAKE" bash "$SCRIPT" 2>&1)"
check "run: the next run after a Docker restart passes, no clean-up" 0 $? "$out" "^LINUX PASS "
out="$(LF_GATE_LINUX_DOCKER_WAIT=0 bash "$SCRIPT" --plan 2>&1)"
check "LF_GATE_LINUX_DOCKER_WAIT of 0 is refused" 2 $? "$out" "LF_GATE_LINUX_DOCKER_WAIT is not a number"

# L3: a TERM stops the build at once, and the export is removed.
# The stand-in's log is emptied first, so that the wait is for THIS run's
# build (the re-read's L-d): a TERM before it would miss the kill path.
rm -rf "$LF_GATE_DIR/linux"
: >"$FAKE_LOG"
LF_DOCKER="$FAKE" FAKE_SLEEP=60 bash "$SCRIPT" >"$TMP/term.out" 2>&1 &
pid=$!
started=0
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
  if grep -q '^context has the Dockerfile$' "$FAKE_LOG"; then
    started=1
    break
  fi
  sleep 0.5
done
[ "$started" -eq 1 ] || fail "run: the stand-in's build never started, so TERM was not tested"
sleep 0.5 # the stand-in reaches its sleep
t0="$(date +%s)"
kill -TERM "$pid"
wait "$pid"
rc=$?
took=$(($(date +%s) - t0))
check "run: TERM stops it (exit 130)" 130 "$rc" "$(cat "$TMP/term.out")" "gate-linux: log "
[ "$took" -le 5 ] || fail "run: TERM took ${took}s to stop the build"
[ -z "$(ls -d "$LF_GATE_DIR"/linux/*/src 2>/dev/null)" ] || fail "run: TERM left the export behind"
check "run: ... and the log says so" 0 0 "$(cat "$LF_GATE_DIR"/linux/*/log)" "== stopped by a signal"

if [ "$FAILS" -gt 0 ]; then
  echo "gate-linux-test: $FAILS failed"
  exit 1
fi
echo "gate-linux-test: all passed"
