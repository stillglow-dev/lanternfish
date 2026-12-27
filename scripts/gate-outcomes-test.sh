#!/usr/bin/env bash
# Run the public gate with recorded runner output and a bounded fake
# listing. Only cargo metadata reads the toy crate. No Rust build runs.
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
set -eu
unset CDPATH # with it, cd can go elsewhere, and prints where it went
for v in $(compgen -e); do case "$v" in LF_GATE_*) unset "$v" ;; esac; done
GATE="$(cd "$(dirname "$0")" && pwd)/gate.sh"
# Nor what the gate names in its verdict for the build of the crates in C.
eval "$(sed -n '/^builds_with() {/,/^}$/p' "$GATE")"
for v in $(compgen -e); do ! builds_with "$v" || unset "$v"; done
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars 2>/dev/null)
tmp="$(mktemp -d)"
# Stopped, it ends its own runs and waits for them first: they write there. A
# second signal does not cut that short.
trap 'trap "" INT TERM HUP; kill $(jobs -p) 2>/dev/null || :; wait; rm -rf "$tmp"' EXIT
trap 'trap "" INT TERM HUP; exit 143' INT TERM HUP
# (On a busy machine a listing needs a while to begin; one that is not ended in time
# goes on far longer than the gate waits.)
export LF_GATE_DIR="$tmp/gate" LF_GATE_LIST_S=5 LF_GATE_WAIT_MIN=0 LF_GATE_FF_GRACE_S=0
export LF_GATE_MIN_FREE_GB=0 LF_GATE_STOP_FREE_GB=0 LF_GATE_BASE=main LF_GATE_FULL_EVERY_H=24
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid
export GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
git init -q -b main "$tmp/repo"
cd "$tmp/repo"
mkdir -p crates/lanternfish-daemon/src scripts
printf '[workspace]\nresolver="2"\nmembers=["crates/*"]\n' > Cargo.toml
printf '[package]\nname="lanternfish-daemon"\nversion="0.0.0"\nedition="2021"\n' > crates/lanternfish-daemon/Cargo.toml
cp "$(dirname "$GATE")/../rust-toolchain.toml" .
touch crates/lanternfish-daemon/src/lib.rs scripts/check-no-local-paths.sh scripts/third-party-licenses.py
git add . && git commit -qm base
git checkout -qb lane
echo '// fix' > crates/lanternfish-daemon/src/other.rs
git add . && git commit -qm change
mkdir -p "$LF_GATE_DIR"
printf '%s test\nrepository=%s\n' "$(date +%s)" "$(cd "$tmp/repo/.git" && pwd -P)" > "$LF_GATE_DIR/last-full"

# Shell commands run inside the gate as normal, except the cargo runner.
cat > "$tmp/runner" <<'MOCK'
cargo() {
  case "$1 $2" in
    "nextest --version") echo 'cargo-nextest 0.9.152' ;;
    "nextest run")
      umask >"$LF_GATE_DIR/test-umask"
      echo '    Starting 8 tests across 2 binaries'
      echo '        PASS [   0.010s] ( 1/8) toy first'
      if [ "$SCENARIO" = partial ]; then
        echo '        FAIL [   0.010s] ( 2/8) toy second'
        return 1
      fi
      echo '     Summary [   0.310s] 8 tests run: 8 passed'
      python3 -I -c 'print("<a><testsuite name=\"toy\">" + "".join(
        "<testcase name=\"t%d\"><system-out>test result: ok. 1 passed; 0 failed;</system-out></testcase>" % i
        for i in range(8)) + "</testsuite></a>")' >"$STEPS/junit.xml"
      ;;
    "nextest list")
      if [ "$SCENARIO" = partial_listing ]; then
        exec python3 -I -c 'import signal, sys, time
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
print("partial listing", flush=True)
time.sleep(120)'
      fi
      trap '' TERM
      # Exit on our own eventually so a broken timeout also ends the test.
      exec python3 -I -c 'import pathlib, sys, time
root = pathlib.Path(sys.argv[1])
(root / "listing-ready").touch()
time.sleep(120)
(root / "listing-finished").touch()' "$LF_GATE_DIR"
      ;;
    "test --doc") printf '   Doc-tests toy\nrunning 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured\n' ;;
    *) return 0 ;;
  esac
}
source "$1" HEAD
MOCK
run_gate() {
  bash -c 'source "$1" "$2"' _ "$tmp/runner" "$GATE" > "$tmp/out" 2>&1
}
assert_line() {
  if ! grep -Fq "$1" "$tmp/out"; then
    cat "$tmp/out" >&2
    echo "missing: $1" >&2
    exit 1
  fi
}

# Ubuntu's default: group-writable temp directories, which the product under
# test refuses.
umask 0002

export SCENARIO=partial
if run_gate; then echo 'interrupted test step passed' >&2; exit 1; fi
assert_line 'GATE FAIL'
assert_line 'nextest stopped before its summary (2 of 8 tests finished); doctests: 1 passed, 0 failed, 0 ignored'
test "$(cat "$LF_GATE_DIR/test-umask")" = 0022 ||
  { echo "tests ran under umask $(cat "$LF_GATE_DIR/test-umask"), wanted 0022" >&2; exit 1; }
echo 'ok   a group-writable caller umask (0002) becomes 0022'
echo 'ok   an interrupted nextest run reports its observed progress alongside doctests'

SCENARIO=partial_listing
run_gate || { cat "$tmp/out" >&2; exit 1; }
assert_line 'not counted here: 1 program (tests not counted)'
echo 'ok   a listing that exits successfully on TERM still has no count'

# A stricter umask than 022 is the caller's choice: the gate keeps it.
SCENARIO=complete
umask 0077
run_gate || { cat "$tmp/out" >&2; exit 1; }
test "$(cat "$LF_GATE_DIR/test-umask")" = 0077 ||
  { echo "tests ran under umask $(cat "$LF_GATE_DIR/test-umask"), wanted 0077" >&2; exit 1; }
echo 'ok   a stricter caller umask is kept'
umask 0002
rm "$LF_GATE_DIR/listing-ready"

SCENARIO=complete
run_gate || { cat "$tmp/out" >&2; exit 1; }
assert_line 'GATE PASS'
assert_line 'tests: 9 passed, 0 failed, 0 ignored or left out'
assert_line 'not counted here: 1 program (tests not counted)'
test ! -d "$LF_GATE_DIR/lock"
echo 'ok   a listing ignoring TERM is stopped before its own exit and releases the gate'
test ! -e "$LF_GATE_DIR/listing-finished"

rm "$LF_GATE_DIR/listing-ready"
LF_GATE_LIST_S=120 bash -c 'source "$1" "$2"' _ "$tmp/runner" "$GATE" > "$tmp/out" 2>&1 &
gate_pid=$!
for _ in $(seq 1 1200); do
  [ ! -e "$LF_GATE_DIR/listing-ready" ] || break
  sleep 0.1
done
if [ ! -e "$LF_GATE_DIR/listing-ready" ]; then
  kill -TERM "$gate_pid" 2>/dev/null || true
  wait "$gate_pid" || true
  cat "$tmp/out" >&2
  exit 1
fi
kill -TERM "$gate_pid"
rc=0
wait "$gate_pid" || rc=$?
test "$rc" -eq 130
test ! -d "$LF_GATE_DIR/lock"
test ! -e "$LF_GATE_DIR/listing-finished"
test ! -e "$LF_GATE_DIR/deferred.$gate_pid"
echo 'ok   stopping a gate also bounds a listing that ignores TERM'
