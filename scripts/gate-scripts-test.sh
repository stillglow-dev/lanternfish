#!/usr/bin/env bash
# Tests of the script-tests step of scripts/gate.sh, which runs the script
# test files side by side: every file runs, one that fails, hangs or is
# killed fails the gate, each file's output stays whole and in the listed
# order, no more run at once than the limit, and a gate that is stopped
# leaves none of their processes behind. The gate runs in a throwaway
# repository with toy test files and a stand-in for cargo. No build runs.
# INT, TERM, HUP and QUIT at their defaults, whatever the caller ignores, as
# in gate-test.sh: the signals sent here must arrive.
if [ -z "${LF_TEST_TERM_DFL:-}" ]; then
  LF_TEST_TERM_DFL=1 exec python3 -I -c 'import os, signal, sys
for s in ("SIGINT", "SIGTERM", "SIGHUP", "SIGQUIT", "SIGPIPE", "SIGXFSZ"):
    signal.signal(getattr(signal, s), signal.SIG_DFL)
os.execvp(sys.argv[1], sys.argv[1:])' bash "$0" "$@"
fi
set -uo pipefail
GATE="$(cd "$(dirname "$0")" && pwd)/gate.sh"
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars 2>/dev/null)
TMP="$(mktemp -d)" || exit 1
[ -d "$TMP" ] || exit 1
GATE_PID=""
cleanup() {
  local p
  [ -z "$GATE_PID" ] || kill -KILL "$GATE_PID" 2>/dev/null
  # What a toy left behind when a check fails: the processes it noted.
  for p in $(cat "$TMP"/rec/*.pid 2>/dev/null); do kill -KILL "$p" 2>/dev/null; done
  rm -rf "$TMP"
}
trap cleanup EXIT
FAILS=0
truth() { # name, condition result (0 = ok), what to show when it fails
  if [ "$2" = 0 ]; then echo "ok   $1"; else
    echo "FAIL $1"
    [ -z "${3:-}" ] || printf '%s\n' "$3" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  fi
}

unset CARGO_TARGET_DIR LF_GATE_SCRIPT_JOBS LF_GATE_SCRIPT_S
export LF_GATE_DIR="$TMP/gate" LF_GATE_MIN_FREE_GB=0 LF_GATE_STOP_FREE_GB=0
export LF_GATE_WAIT_MIN=0 LF_GATE_FF_GRACE_S=0 LF_GATE_BASE=main
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid
export GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
export REC="$TMP/rec" MODE=pass

git init -q -b main "$TMP/repo"
cd "$TMP/repo" || exit 1
mkdir -p scripts ops/x eval
touch scripts/check-no-local-paths.sh scripts/third-party-licenses.py
# The toys, in the listed order: eval/test_a.py, then ops/x/b-test.sh, then
# scripts/c-test.sh, d-test.sh and e-test.sh. Each notes that it ran.
cat >eval/test_a.py <<'PY'
import os, pathlib, sys, time
rec = pathlib.Path(os.environ["REC"])
with open(rec / "ran", "a") as f:
    f.write("a\n")
print("a: first line", flush=True)
# In the mode "meet" it can only pass while the last file runs beside it.
if os.environ["MODE"] == "meet":
    end = time.monotonic() + 20
    while not (rec / "e.started").exists():
        if time.monotonic() > end:
            print("a: e never started")
            sys.exit(1)
        time.sleep(0.05)
    time.sleep(1)
print("a: last line", file=sys.stderr)
PY
cat >ops/x/b-test.sh <<'SH'
echo b >>"$REC/ran"
echo "b: out"
[ "$MODE" != fail ] || { echo "b: this one fails"; exit 3; }
[ "$MODE" != killed ] || kill -KILL $$
if [ "$MODE" = hang ]; then
  # Deaf to TERM, and a child in a process group of its own.
  trap '' TERM
  set -m
  sleep 300 &
  echo $! >"$REC/child.pid"
  set +m
  echo $$ >"$REC/hung.pid"
  while :; do sleep 1; done
fi
if [ "$MODE" = stop ]; then
  d="$(mktemp -d "$REC/own.XXXXXX")"
  trap 'rm -rf "$d"' EXIT
  set -m
  sleep 300 &
  echo $! >"$REC/child.pid"
  set +m
  echo $$ >"$REC/hung.pid"
  sleep 300
fi
printf 'b: no newline at the end'
SH
cat >scripts/c-test.sh <<'SH'
echo c >>"$REC/ran"
if [ "$MODE" = count ]; then
  # How many of c, d and e run at once, as each of them sees it.
  : >"$REC/in.$$"
  sleep 0.7
  ls "$REC" | grep -c '^in\.' >>"$REC/seen"
  sleep 0.3
  rm "$REC/in.$$"
fi
echo "c: out"
SH
sed 's/c: out/d: out/; s/echo c >>/echo d >>/' scripts/c-test.sh >scripts/d-test.sh
sed 's/c: out/e: out/; s/echo c >>/: >"$REC\/e.started"; echo e >>/' scripts/c-test.sh >scripts/e-test.sh
git add . && git commit -q -m base

cat >"$TMP/runner" <<'MOCK'
cargo() {
  case "$1 $2" in
    "nextest --version") echo 'cargo-nextest 0.9.152' ;;
    "nextest run") echo '     Summary [   0.310s] 8 tests run: 8 passed' ;;
    "test --doc") echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured' ;;
  esac
}
gate="$1"
shift
source "$gate" --full HEAD
MOCK
gate() { # MODE: runs a full gate of the toys, 90 s at most; sets rc, out and log
  local end=$((SECONDS + 90))
  MODE="$1"
  rm -rf "$REC"
  mkdir "$REC"
  bash "$TMP/runner" "$GATE" >"$TMP/out" 2>&1 &
  GATE_PID=$!
  while kill -0 "$GATE_PID" 2>/dev/null; do
    if [ "$SECONDS" -ge "$end" ]; then
      echo "the gate did not end in 90 s" >>"$TMP/out"
      kill -KILL $(cat "$REC"/*.pid 2>/dev/null) 2>/dev/null
      break
    fi
    sleep 0.1
  done
  wait "$GATE_PID"
  rc=$?
  GATE_PID=""
  out="$(cat "$TMP/out")"
  log="$(sed -n '/^== script-tests: /,/^== script-tests: exit /p' "$(sed -n 's/^gate: .*, log \(.*\.log\)$/\1/p' "$TMP/out")" 2>&1)"
}
all_ran() { # name: each of the five ran, once
  truth "$1" "$([ "$(LC_ALL=C sort "$REC/ran" | tr '\n' ' ')" = "a b c d e " ]; echo $?)" "$(cat "$REC/ran")"
}
gone() { # name: no process a toy noted is there, 5 s at most after the gate
  local p left="" n
  for n in 1 2 3 4 5 6; do
    left=""
    for p in $(cat "$REC"/*.pid 2>/dev/null); do
      kill -0 "$p" 2>/dev/null && left="$left $p"
    done
    [ -n "$left" ] || break
    sleep 1
  done
  truth "$1" "$([ -s "$REC/child.pid" ] && [ -s "$REC/hung.pid" ] && [ -z "$left" ]; echo $?)" "left:$left"
}
FAILED_AS='^GATE FAIL [0-9a-f]*: script-tests \[full: --full was given\] ('

# ---- side by side, and read as if one after another
gate meet
truth "the first file can meet the last: they run side by side" \
  "$([ "$rc" = 0 ] && grep -q '^GATE PASS [0-9a-f]* \[full: --full was given\] (' <<<"$out"; echo $?)" "$out
$log"
all_ran "every file ran, once"
want="-- eval/test_a.py
a: first line
a: last line
-- ops/x/b-test.sh
b: out
b: no newline at the end
-- scripts/c-test.sh
c: out
-- scripts/d-test.sh
d: out
-- scripts/e-test.sh
e: out"
truth "each file's output is whole, under its name, in the listed order" \
  "$([ "$(grep -v -e '^== ' -e '^--- ' <<<"$log")" = "$want" ]; echo $?)" "$log"
truth "the record beside the pass lists the files as before" \
  "$(grep -qx 'scripts=eval/test_a.py ops/x/b-test.sh scripts/c-test.sh scripts/d-test.sh scripts/e-test.sh' "$LF_GATE_DIR/proof/$(git rev-parse HEAD)"; echo $?)"

# ---- the limit
export LF_GATE_SCRIPT_JOBS=2
gate count
truth "a limit of two: never more than two at once, and two are" \
  "$([ "$rc" = 0 ] && [ "$(sort -n "$REC/seen" | tail -1)" = 2 ]; echo $?)" "$(cat "$REC/seen" 2>&1)"
all_ran "... and every file still ran, once"
unset LF_GATE_SCRIPT_JOBS

# ---- one failure among them fails the gate
gate fail
truth "one file that fails, the others passing: GATE FAIL names the step" \
  "$([ "$rc" = 1 ] && grep -q "$FAILED_AS" <<<"$out"; echo $?)" "$out"
truth "... the log says which file, and with what exit" \
  "$(grep -q '^--- ops/x/b-test.sh: exit 3' <<<"$log" && grep -q '^--- failed: ops/x/b-test.sh$' <<<"$log"; echo $?)" "$log"
all_ran "... and the others still ran"

gate killed
truth "a file killed by a signal fails the gate" "$([ "$rc" = 1 ] && grep -q "$FAILED_AS" <<<"$out"; echo $?)" "$out"
truth "... the log says so" "$(grep -q '^--- ops/x/b-test.sh: killed by signal 9' <<<"$log"; echo $?)" "$log"
all_ran "... and the others still ran"

export LF_GATE_SCRIPT_S=2
gate hang
truth "a file that hangs is stopped at the limit and fails the gate" \
  "$([ "$rc" = 1 ] && grep -q "$FAILED_AS" <<<"$out"; echo $?)" "$out"
truth "... the log says so, after what the file had written" \
  "$(grep -A1 '^b: out$' <<<"$log" | grep -q '^--- ops/x/b-test.sh: stopped: still running after 2 s'; echo $?)" "$log"
all_ran "... and the others still ran"
gone "... and nothing of it is left, deaf to TERM or in a process group of its own"
unset LF_GATE_SCRIPT_S

# ---- a gate stopped while they run
stopped() { # SIGNAL
  MODE=stop
  rm -rf "$REC"
  mkdir "$REC"
  # A process group of its own, signalled whole, as a terminal's Ctrl-C is.
  set -m
  bash "$TMP/runner" "$GATE" >"$TMP/out" 2>&1 &
  GATE_PID=$!
  set +m
  local n
  for n in $(seq 1 200); do
    [ ! -s "$REC/hung.pid" ] || break
    sleep 0.1
  done
  kill -"$1" -- "-$GATE_PID"
  wait "$GATE_PID"
  rc=$?
  GATE_PID=""
  truth "$1 to the gate while the files run: it stops" "$([ "$rc" = 130 ]; echo $?)" "exit $rc, $(cat "$TMP/out")"
  gone "... and nothing of theirs is left"
  truth "... the file removed its own temporary directory" "$(! ls -d "$REC"/own.* >/dev/null 2>&1; echo $?)"
  truth "... the lock is given back, and no verdict is recorded" \
    "$([ ! -e "$LF_GATE_DIR/lock" ] && ! grep -q '^GATE ' "$TMP/out"; echo $?)" "$(cat "$TMP/out")"
}
stopped INT
stopped TERM

[ "$FAILS" -eq 0 ] || exit 1
