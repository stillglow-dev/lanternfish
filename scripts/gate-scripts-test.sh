#!/usr/bin/env bash
# Tests of the script-tests step of scripts/gate.sh, which runs the script
# test files side by side: every file runs, one that fails, hangs or is
# killed fails the gate, each file's output stays whole and in the listed
# order, no more run at once than the limit, and a gate that is stopped
# leaves none of their processes behind. Also what a pass needs besides: a
# plan that is the one that was made, counts that no test can imitate, a stored
# verdict; a tree that is the commit's before and after the steps; nothing of the
# caller's that could turn a failure into a pass; and that a gate stopped in any step ends all that the step started.
# The gate runs in a throwaway repository with toy test files and a stand-in
# for cargo. No build runs.
# At the end the same for the shells of ops/install/install-test.sh.
# INT, TERM, HUP and QUIT at their defaults, whatever the caller ignores, as
# in gate-test.sh: the signals sent here must arrive.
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
set -uo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
for v in $(compgen -e); do case "$v" in LF_GATE_*) unset "$v" ;; esac; done
# The parts have nothing in common and mostly wait, so without an argument they
# run side by side, each as a run of this script of its own (--part NAME), and
# their output follows one after another.
PARTS="proof found limits stop deep faults config tree"
PART=""
case "${1:-} ${2:-}" in
  " ") ;;
  "--part proof" | "--part found" | "--part limits" | "--part stop" | "--part deep" | "--part faults" | "--part config" | "--part tree") PART="$2" ;;
  *) echo "usage: gate-scripts-test.sh [--part ${PARTS// /|}]" >&2; exit 2 ;;
esac
GATE="$(cd "$(dirname "$0")" && pwd)/gate.sh"
# Nor what the gate names in its verdict for the build of the crates in C.
eval "$(sed -n '/^builds_with() {/,/^}$/p' "$GATE")"
for v in $(compgen -e); do ! builds_with "$v" || unset "$v"; done
INSTALL_TEST="$(cd "$(dirname "$0")/.." && pwd)/ops/install/install-test.sh"
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars 2>/dev/null)
TMP="$(mktemp -d)" || exit 1
[ -d "$TMP" ] || exit 1
if [ -z "$PART" ]; then
  # Stopped, it stops its runs and waits for them: they clean up themselves.
  trap 'trap "" INT TERM HUP; kill $(jobs -p) 2>/dev/null || :; wait; rm -rf "$TMP"' EXIT
  trap 'trap "" INT TERM HUP; exit 143' INT TERM HUP
  for p in $PARTS; do
    # (-u: a job in the background starts with INT ignored.)
    env -u LF_TEST_TERM_DFL bash "$0" --part "$p" >"$TMP/$p" 2>&1 </dev/null &
    eval "RUN_$p=$!"
  done
  BAD=""
  for p in $PARTS; do
    eval "wait \"\$RUN_$p\"" && rc=0 || rc=$?
    cat "$TMP/$p"
    # Its last line, so that a part cut short is none that passed.
    [ "$rc" = 0 ] && tail -n 1 "$TMP/$p" | grep "^gate-scripts-test.sh: [1-9][0-9]* checks of the part $p, 0 failed$" >/dev/null ||
      BAD="$BAD $p (exit $rc)"
  done
  [ -z "$BAD" ] || { echo "gate-scripts-test.sh: FAILED:$BAD"; exit 1; }
  exit 0
fi
GATE_PID=""
noted() { # the processes a toy noted that still run
  local f p
  for f in "$REC"/*.pid; do
    # By their start too: the system gives the id of a dead one to another.
    p="$(cat "$f" 2>/dev/null)"
    [ -n "$p" ] && [ "$(ps -o lstart= -p "$p" 2>/dev/null)" = "$(cat "$f.start")" ] || continue
    case "$(ps -o stat= -p "$p" 2>/dev/null)" in "" | [ZX]*) ;; *) echo "$p" ;; esac
  done
}
facts() { # PID...: what they are and what they do
  local f p
  for p; do
    for f in "$REC"/*.pid; do [ "$(cat "$f")" != "$p" ] || echo "$p was noted as $(basename "$f" .pid)"; done
    ps -o pid,ppid,pgid,stat,lstart,etime,wchan,args -p "$p"
    grep -E '^(State|PPid|SigQ|SigPnd|ShdPnd|SigBlk|SigIgn|SigCgt):' "/proc/$p/status" 2>/dev/null
  done
}
cleanup() {
  # A second signal does not cut this short, and what still ran would write in
  # the directory.
  trap '' INT TERM HUP
  local p
  [ -z "$GATE_PID" ] || { kill -TERM "$GATE_PID"; wait "$GATE_PID"; } 2>/dev/null
  # What a toy left behind when a check fails.
  for p in $(noted) $(cat "$TMP"/foreign.pid* 2>/dev/null | sort -un); do kill -KILL "$p" 2>/dev/null; done
  rm -rf "$TMP"
}
trap cleanup EXIT
trap 'trap "" INT TERM HUP; exit 143' INT TERM HUP
FAILS=0 CHECKS=0
truth() { # name, condition result (0 = ok), what to show when it fails
  CHECKS=$((CHECKS + 1))
  if [ "$2" = 0 ]; then echo "ok   $1"; else
    echo "FAIL $1"
    [ -z "${3:-}" ] || printf '%s\n' "$3" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  fi
}

unset CARGO_TARGET_DIR
# Named in the verdict when set, which is compared here.
unset LANTERNFISH_GIT LANTERNFISH_RG LANTERNFISH_GREP LANTERNFISH_ZOEKT_BIN LANTERNFISH_ZOEKT_RE2_BIN \
  LANTERNFISH_REQUIRE_ZOEKT LANTERNFISH_REQUIRE_ZOEKT_RE2
export LF_GATE_DIR="$TMP/gate" LF_GATE_MIN_FREE_GB=0 LF_GATE_STOP_FREE_GB=0
export LF_GATE_WAIT_MIN=0 LF_GATE_FF_GRACE_S=0 LF_GATE_BASE=main
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid
export GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
export REC="$TMP/rec" MODE=pass
PS="$(command -v ps)" # not a stand-in, which the toys would find first
export PS
note() { # NAME PID
  "$PS" -o lstart= -p "$2" >"$REC/$1.pid.start"
  echo "$2" >"$REC/$1.pid"
}
export -f note

git init -q -b main "$TMP/repo"
cd "$TMP/repo" || exit 1
mkdir -p scripts ops/x eval
touch scripts/check-no-local-paths.sh scripts/third-party-licenses.py
printf '[workspace]\nmembers = []\n' >Cargo.toml
cp "$(dirname "$GATE")/../rust-toolchain.toml" . # the real one, so that no other is needed
# The toys, in the listed order: eval/test_a.py, then ops/x/b-test.sh, then
# scripts/c-test.sh, d-test.sh and e-test.sh. Each notes that it ran.
cat >eval/test_a.py <<'PY'
import os, pathlib, signal, sys, time
rec = pathlib.Path(os.environ["REC"])
with open(rec / "ran", "a") as f:
    f.write("a\n")
print("a: first line", flush=True)
print("%070000d" % 0, flush=True)
if sys.stdin.read():
    print("a: reads what the gate was given to read")
    sys.exit(1)
if signal.getsignal(signal.SIGCHLD) == signal.SIG_IGN:
    print("a: started with SIGCHLD ignored")
    sys.exit(1)
# In the mode "meet" it can only pass while the last file runs beside it.
if os.environ["MODE"] == "late":
    time.sleep(1)  # so that c starts a second after b
if os.environ["MODE"] == "meet":
    end = time.monotonic() + 20
    while not (rec / "e.started").exists():
        if time.monotonic() > end:
            print("a: e never started")
            sys.exit(1)
        time.sleep(0.05)
    time.sleep(1)
print("a: last line", file=sys.stderr)
if os.environ["MODE"] == "skips":
    print("OK (skipped=2)")
PY
cat >ops/x/b-test.sh <<'SH'
echo b >>"$REC/ran"
echo "b: out"
# What the gate, nextest, cargo and the gate's runner write.
case "$MODE" in imitate*)
  echo '== script-tests: exit 0'
  echo '== test: cargo nextest run --workspace'
  echo '     Summary [   0.310s] 8 tests run: 8 passed'
  echo '== test: cargo test --workspace'
  echo 'test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured'
  echo 'test imitated ... FAILED'
  echo '== script-tests: run_script_tests'
  echo '--- 5 files, 2 at a time, 0 s'
esac
[ "$MODE" != fail ] || { echo "b: this one fails"; exit 3; }
[ "$MODE" != killed ] || kill -KILL $$
# Ends with 0, but nothing is left to say so.
if [ "$MODE" = unproven ]; then
  sleep 300 &
  note child $!
  note hung $!
  kill -KILL "$PPID"
  exit 0
fi
if [ "$MODE" = leave ]; then # passes, but for a job deaf to TERM
  (trap '' TERM; exec sleep 300) &
  note child $!
  note hung $!
fi
if [ "$MODE" = hang ]; then
  # Deaf to TERM, and so is its child.
  trap '' TERM
  sleep 300 &
  note child $!
  note hung $$
  while :; do sleep 1; done
fi
if [ "$MODE" = slow ] || [ "$MODE" = late ]; then
  # Told to stop, it needs five seconds more ("slow"), or does not stop ("late").
  trap ': >"$REC/told"; [ "$MODE" = late ] || { sleep 5; : >"$REC/tidied"; exit; }' TERM
  while :; do sleep 0.1; done
fi
if [ "$MODE" = stop ]; then
  # Its clean-up takes a second, as does that of the shells it starts. The
  # child notes the TERM it gets.
  own='d="$(mktemp -d "$REC/own.XXXXXX")"; trap "sleep 1; rm -rf \"$d\"" EXIT'
  eval "$own"
  for n in 1 2 3 4 5 6 7 8; do bash -c "$own; sleep 300; :" & done
  bash -c 'trap ": >\"\$REC/told\"; exit" TERM
    sleep 300 &
    note sleep $!
    wait' &
  note child $!
  until [ -s "$REC/sleep.pid" ] && [ "$(ls -d "$REC"/own.* | wc -l)" -eq 9 ]; do sleep 0.1; done
  sleep 0.3
  "$PS" -o ppid= -p "$PPID" >"$REC/runner"
  note hung $$
  sleep 300
fi
if [ "$MODE" = between ]; then
  # TERM for the runner once this file has ended and others are to come, from
  # a process group that does not end with the file.
  runner="$("$PS" -o ppid= -p "$PPID")"
  set -m
  (while kill -0 "$PPID"; do sleep 0.01; done; kill -TERM $runner) >/dev/null 2>&1 &
  set +m
fi
if [ "$MODE" = hold ]; then
  note hung $$
  until [ -e "$REC/go" ]; do sleep 0.1; done
fi
printf 'b: no newline at the end'
SH
cat >scripts/c-test.sh <<'SH'
echo c >>"$REC/ran"
mktemp -d "$TMPDIR/left.XXXXXX" >>"$REC/left" # and nobody removes it (macOS's mktemp goes by TMPDIR only when told)
echo "build dir: ${CARGO_BUILD_BUILD_DIR:-}${CARGO_TARGET_DIR:-}" >"$REC/build-dir"
if [ "$MODE" = count ]; then
  # How many of c, d and e run at once, as each of them sees it.
  : >"$REC/in.$$"
  sleep 0.7
  ls "$REC" | grep -c '^in\.' >>"$REC/seen"
  sleep 0.3
  rm "$REC/in.$$"
fi
[ "$MODE" != skips ] || { echo "skip the other half: no such tool"; echo "ok   skipped: not one of them"; }
if [ "$MODE" = late ]; then
  # Ends well, but only while the runner is busy stopping b.
  until [ -e "$REC/told" ]; do sleep 0.1; done
fi
echo "c: out"
SH
sed 's/c: out/d: out/; s/echo c >>/echo d >>/' scripts/c-test.sh >scripts/d-test.sh
sed 's/c: out/e: out/; s/echo c >>/: >"$REC\/e.started"; echo e >>/' scripts/c-test.sh >scripts/e-test.sh
# A step's toy: a process with children of each kind, however deep.
echo 'echo "${GIT_ATTR_NOSYSTEM:-}" >"$REC/paths.attr"
[ "$MODE" != tty ] || cat /dev/tty || exit
[ "${DEEP_IN:-}" != paths ] || python3 -I "$TMP/deep.py"' >scripts/check-no-local-paths.sh
git add . && git commit -q -m base
export TMP
cat >"$TMP/deep.py" <<'PY'
import os, signal, subprocess, sys, time
E = {k: os.environ[k] for k in ("REC", "PS", "MODE", "TMP")}
def note(name):
    me = str(os.getpid())
    start = subprocess.run([E["PS"], "-o", "lstart=", "-p", me], stdout=subprocess.PIPE).stdout
    with open(E["REC"] + "/" + name + ".pid.start", "wb") as f:
        f.write(start)
    with open(E["REC"] + "/" + name + ".pid", "w") as f:
        f.write(me + "\n")
def stay(name):
    note(name)
    time.sleep(300)
    os._exit(0)
print("deep: words of its own", flush=True)
if sys.argv[1:]:
    stay(sys.argv[1])
if os.fork() == 0:  # below the first process of the step
    if os.fork() == 0:
        stay("child")
    if os.fork() == 0:
        os.setpgid(0, 0)
        if os.fork() == 0:
            stay("ingroup")
        stay("group")
    if os.fork() == 0:  # a session of its own, and no parent any more
        time.sleep(1)  # not while the guard makes its first look
        for _ in range(2):
            os.setsid()
            if os.fork():
                os._exit(0)
        stay("orphan")
    if os.fork() == 0:  # sheds all three, the parent after three seconds
        if os.fork() == 0:
            os.setsid()
            os.execve(sys.executable, ["python3", "-I", __file__, "shedder"], E)
        time.sleep(3)
        os._exit(0)
    if E["MODE"] == "deepdeaf" and os.fork() == 0:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        os.setpgid(0, 0)
        stay("deaf")
    time.sleep(3.5)
    note("hung")
    os._exit(0) if E["MODE"] == "deepend" else time.sleep(300)
    os._exit(0)
os.wait()
PY
# Not of the gate: notes each signal that it gets, and goes on.
cat >"$TMP/foreign.py" <<'PY'
import os, signal, sys, time
def hit(sig, _):
    with open(sys.argv[1] + ".hit", "a") as f:
        f.write("%d\n" % sig)
for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP, signal.SIGCONT):
    signal.signal(s, hit)
with open(sys.argv[1], "w") as f:
    f.write("%d\n" % os.getpid())
time.sleep(600)
PY
cat >"$TMP/runner" <<'MOCK'
ran() { # N [FAILED]: nextest runs N tests, and reports them
  echo "    Starting $1 tests across 2 binaries"
  report "$1" "${2:-0}" >"$STEPS/junit.xml"
}
report() { # N FAILED [what the first one says]
  local i
  echo '<testsuites><testsuite name="toy::a">'
  for i in $(command seq 1 "$1"); do
    echo "<testcase name=\"t$i\">$([ "$i" -gt "$2" ] || echo '<failure/>')<system-out>"
    [ "$i" != 1 ] || echo "${3:-}"
    echo "test result: ok. 1 passed; 0 failed;</system-out></testcase>"
  done
  echo '</testsuite></testsuites>'
}
program() { # NAME P F I: what cargo test shows of a program
  echo "     Running $1 (target/debug/deps/a-1)"
  echo "running $(($2 + $3 + $4)) tests"
  [ "$MODE" != cargoloud ] || echo 'test result: ok. 99 passed; 0 failed; 0 ignored; 0 measured'
  echo "test result: ok. $2 passed; $3 failed; $4 ignored; 0 measured"
}
cargo() {
  case "$1 $2" in
    "nextest --version")
      case "$MODE" in cargo* | imitate_cargo) false ;; esac && echo "cargo-nextest ${TOY_NEXTEST-0.9.152 (26ebeda79 2026-11-13)}" ;;
    "clippy --workspace")
      [ "${DEEP_IN:-}" != clippy ] || python3 -I "$TMP/deep.py"
      [ "$MODE" != tty ] || { command cat /dev/tty; return; }
      case "$MODE" in # ends with a failure, that of the step's shell gets lost, or not
        lost_exec) builtin exec true ;;
        lost_exit) exit 0 ;;
        lost_command) command true; return 5 ;;
        told) builtin kill -TERM 0; command sleep 0.2; return 0 ;; # to the step's own process group
      esac
      echo "clippy: words of its own"
      [ -z "$(command cat)" ] || { echo "clippy: reads what the gate was given to read"; return 1; }
      command env >"$REC/step.env"
      declare -F >"$REC/step.functions"
      [ "$MODE" != moves ] || command git branch -q -f main other
      [ "$MODE" != where ] || (cd "$(command git rev-parse --git-common-dir)" && pwd -P) >"$REC/repository"
      # What a step can do to the tree; its working directory is the worktree.
      case "$MODE" in
        tree_edit) echo '# more' >>eval/test_a.py ;;
        tree_lock) echo '# more' >>Cargo.lock ;;
        tree_older) command git checkout -q HEAD~1 ;;
        tree_there) command git checkout -q HEAD~1 && command git checkout -q - ;;
        tree_marked) command git update-index --skip-worktree eval/test_a.py && echo '# more' >>eval/test_a.py ;;
        tree_cached) # the same size and time, which is all that the index looks at
          command cp -p eval/test_a.py "$REC/was" && sed 's/first line/FIRST line/' "$REC/was" >eval/test_a.py &&
            touch -r "$REC/was" eval/test_a.py ;;
        tree_back) command cp eval/test_a.py "$REC/was" && echo x >eval/test_a.py && command cp "$REC/was" eval/test_a.py ;;
        tree_moved) # away and back, with the time that it had; another in its place meanwhile
          command mv eval/test_a.py "$REC/was" && echo x >eval/test_a.py && command mv "$REC/was" eval/test_a.py ;;
        tree_moved_dir)
          command mv eval "$REC/was" && command cp -R "$REC/was" eval && echo x >eval/test_a.py && rm -r eval && command mv "$REC/was" eval ;;
        tree_touched) # written in place and written back, with the time that it had
          command cp -p eval/test_a.py "$REC/was" && echo x >eval/test_a.py && command cat "$REC/was" >eval/test_a.py &&
            touch -r "$REC/was" eval/test_a.py ;;
        tree_came) echo x >eval/new.py && rm eval/new.py ;;
        tree_link_dir) command mv eval "$REC/was" && ln -s "$REC/was" eval ;;
        tree_ignored_dir) echo x >eval/x.o ;;
        tree_mode) chmod +x eval/test_a.py ;;
        tree_gone) rm eval/note.txt ;;
        tree_link) rm eval/note.txt && ln -s nowhere eval/note.txt ;;
        tree_index) command git rm -q --cached eval/test_a.py ;;
        tree_new) echo x >eval/new.py ;;
        tree_repo) command git init -q eval/repo && echo x >eval/repo/f ;;
        tree_hidden) mkdir eval/new && echo '*' | command tee eval/new/.gitignore >eval/new/f ;;
        tree_ignored) mkdir out && echo x >out/f ;;
      esac
      if [ "$MODE" = lowdisk ]; then
        : >"$REC/full"
        command sleep 300 &
        note child $!
        note hung $!
        wait
      fi
      # Left by this step, it writes to its output while the tests run.
      if [ "$MODE" = late_words ]; then
        (command sleep 0.5; while :; do echo '     Summary [   0.310s] 8 tests run: 8 passed'; command sleep 0.05; done) &
        note child $!
        note hung $!
      fi
      ;;
    "nextest run")
      echo "$*" >>"$REC/nextest"
      [ "${DEEP_IN:-}" != test ] || python3 -I "$TMP/deep.py"
      [ "$MODE" != late_words ] || command sleep 1
      case "$MODE" in
        none | imitate | late_words) ran 0; echo '     Summary [   0.000s] 0 tests run: 0 passed' ;;
        silent) ;;
        loud) # a test that fails and prints a Summary, before the true one
          ran 8 1
          echo '     Summary [   0.310s] 99 tests run: 99 passed'
          echo '     Summary [   0.310s] 8 tests run: 7 passed, 1 failed'
          return 100
          ;;
        fails_well) ran 8 1; echo '     Summary [   0.310s] 8 tests run: 7 passed, 1 failed' ;; # and exit code 0
        short_summary) ran 8; echo '     Summary [   0.310s] 7 tests run: 7 passed' ;;
        early_summary) ran 8; echo '     Summary [   0.310s] 7/8 tests run: 7 passed' ;;
        short_start) ran 8 | sed 's/Starting 8/Starting 9/'; echo '     Summary [   0.310s] 8 tests run: 8 passed' ;;
        short_report) ran 8; report 7 0 >"$STEPS/junit.xml"; echo '     Summary [   0.310s] 8 tests run: 8 passed' ;;
        no_report) ran 8; command rm "$STEPS/junit.xml"; echo '     Summary [   0.310s] 8 tests run: 8 passed' ;;
        exits) ran 8; sed 's/^test result: ok.*;</</' "$STEPS/junit.xml" >"$REC/junit" && command cp "$REC/junit" "$STEPS/junit.xml"
          echo '     Summary [   0.310s] 8 tests run: 8 passed' ;;
        skips) ran 8; report 8 0 'skipped: set LANTERNFISH_X to run this' >"$STEPS/junit.xml"
          echo '     Summary [   0.310s] 8 tests run: 8 passed' ;;
        *) ran 8; echo '     Summary [   0.310s] 8 tests run: 8 passed' ;;
      esac
      case "$MODE" in # the runner's last word, from another step
        idle) echo '--- 5 files, 2 at a time, 0 s' ;;
      esac
      ;;
    "test --workspace")
      case "$MODE" in
        cargoloud) program tests/a.rs 2 0 1 ;;
        cargoexit) program tests/a.rs 2 0 1; program tests/b.rs 3 0 0 | sed '$d'; program tests/c.rs 1 0 0 ;;
        cargofew) program tests/a.rs 2 0 1; program tests/b.rs 3 0 0 | sed 's/3 passed/1 passed/' ;;
        cargomute) program tests/a.rs 2 0 1; program tests/b.rs 3 0 0 | sed -n 1p ;;
        *) program tests/a.rs 0 0 0 ;;
      esac
      ;;
    "metadata --locked") echo '{"packages": [{"name": "a"}]}' ;; # the workspace's one crate, to a gate that asks
    "test --doc")
      echo '   Doc-tests a'
      echo 'running 1 test'
      case "$MODE" in
        docexit) ;;
        docfails_well) echo 'test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured' ;; # and exit code 0
        *) echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured' ;;
      esac
      ;;
  esac
}
# The gate's runner of the script tests.
exec() {
  # The gate starts itself anew, without the names that its shell cannot unset:
  # here that is this file again, with the stand-ins.
  if [ "$1" = env ] && [ $# -gt 3 ] && [ "${*:$#-2}" = "$gate --full HEAD" ]; then builtin exec "${@:1:$#-3}" "$0" "$gate"; fi
  echo "$*" >"$REC/runner.starts"
  [ "$MODE" != idle ] || builtin exec true # ends well and has run nothing
  case "$MODE" in
    fewer | imitate_fewer) builtin exec "${@:1:$#-1}" ;; # the last file is lost
    twice) builtin exec "$@" "${@:$#}" ;;                # it runs twice
    other) builtin exec "${@:1:$#-1}" "${@:$#-1:1}" ;;   # another in its place
  esac
  builtin exec "$@"
}
# The plan is made by the program that the gate gives with -c and that knows
# WHY_FULL. In the mode "plan" the gate is told to stop while it is made. The
# modes "bad_..." are a maker that is wrong: the plan has a seal that fits it.
wrong() { # sed script for the plan's six lines
  command python3 "${@:2}" | sed -n 1,6p | sed "$1" | command python3 -I -c 'import hashlib, sys
t = sys.stdin.buffer.read()
sys.stdout.buffer.write(t + hashlib.sha256(t).hexdigest().encode() + b"\n")'
}
python3() {
  if [ "$2" = -c ] && [[ "$3" = *WHY_FULL* ]]; then
    case "$MODE" in
      empty) return 0 ;;
      short) command python3 "$@" | sed -n 1,3p; return ;;
      unsealed) command python3 "$@" | sed '$d'; return ;;
      dropped) command python3 "$@" | sed '4s/ [^ ]*$//'; return ;;
      doubled) command python3 "$@" | sed '4s/ \([^ ]*\)$/ \1 \1/'; return ;;
      bad_tier) wrong '1s/^full/fuller/' "$@"; return ;;
      bad_lint) wrong '2s/.*//' "$@"; return ;;
      bad_crates) wrong '3s/.*//' "$@"; return ;;
      bad_files) wrong '4s/.*//' "$@"; return ;;
    esac
    if [ "$MODE" = plan ]; then
      command python3 "$@"
      : >"$REC/planned"
      kill -TERM $$
      return
    fi
  fi
  # No digest of a plan can be had, and the plan is empty: all that is read from
  # a pipe. (What the gate asks of the environment itself is no such thing.)
  [ "$MODE" != empty ] || [ "$2" != -c ] || [[ "$3" != *sys.stdin* ]] || return 0
  # In the mode "nonames" the names of the environment cannot be had, once the
  # gate has begun; in the modes "nonames_first" and "nonames_cut" not even those
  # that are none to the shell, at its start: the program fails, or ends well
  # and has said nothing.
  if [ "$2" = -c ] && [[ "$3" = *os.environb* ]]; then
    case "$MODE ${4:-}" in
      "nonames ") return 0 ;;
      "nonames_first odd") return 1 ;;
      "nonames_cut odd") return 0 ;;
    esac
  fi
  command python3 "$@"
}
# In the mode "nocheckout" git makes no worktree and checks nothing out.
git() {
  case "$MODE $*" in "nocheckout "*" checkout "* | "nocheckout "*" worktree add "*) return 1 ;; esac
  command git "$@"
}
# In the mode "altered" the list of the files is another after the plan is made.
# In the mode "lost_wait" the step LOSE ends with 9, and the gate hears 0; in the
# mode "unguarded" the guard of clippy ends before it has begun.
wait() {
  local rc
  [ "$MODE" != altered ] || SCRIPT_TESTS=scripts/c-test.sh
  builtin wait "$@"
  rc=$?
  if [ "$MODE" = lost_wait ] && [ "${name:-}" = "$LOSE" ]; then
    echo 9 >"$STEPS/ended"
    return 0
  fi
  return "$rc"
}
# What each guard is told: the gate, the step, its limit and its grace.
env() {
  if [ "${1:-} ${3:-}" = "python3 -c" ]; then
    echo "${@:5:4}" >>"$REC/guards"
    [ "$MODE ${name:-}" != "unguarded clippy" ] || exit 1
    builtin exec env "$@" # the gate's own child is the guard
  fi
  command env "$@" # a step: its shell has to outlive it
}
# On a machine under load a process lives on for a moment after its KILL, and one
# goes on for a moment after its STOP.
kill() {
  if [ "$MODE $1" = "nextsleep -STOP" ]; then
    (command sleep 0.5; builtin kill "$@") >/dev/null 2>&1 &
    return 0
  fi
  if [ "$MODE" = slowkill ] && [ -s "$REC/sleeper.pid" ] && [ "$*" = "-KILL $(command cat "$REC/sleeper.pid")" ]; then
    (command sleep 0.5; builtin kill "$@") >/dev/null 2>&1 &
  else builtin kill "$@"; fi
}
# The sleep of the disk's watcher is over just when the gate has asked for it: the
# watcher has two seconds for its next one.
pgrep() {
  local was n
  [ "$MODE" = nextsleep ] || { command pgrep "$@"; return; }
  was="$(command cat "$REC/sleeper.pid")"
  command pgrep "$@"
  : >"$REC/asked" # ends it
  for n in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    [ "$(command cat "$REC/sleeper.pid")" = "$was" ] || break
    command sleep 0.1
  done
}
# A signal while a step is being started.
set() {
  [ "$MODE $*" != "early +m" ] || kill -TERM $$
  builtin set "$@"
}
# After clippy the file `go` cannot be written.
cat() {
  command cat "$@"
  [ "$MODE ${1##*/}" != "nogo clippy.out" ] || mkdir "$STEPS/go"
}
# A verdict that cannot be stored whole.
mv() { case "$MODE $1" in "nomv "*/verdict.*) return 1 ;; esac; command mv "$@"; }
printf() {
  case "$MODE $2" in "halfverdict GATE PASS"*) builtin printf 'GATE PASS'; return 0 ;; esac
  builtin printf "$@"
}
df() {
  if [ "$MODE" = lowdisk ] && [ -e "$REC/full" ]; then
    builtin printf 'x\nx 1 1 0 100%% /\n'
  else command df "$@"; fi
}
# The watcher of the disk notes itself and its sleep. In the mode "nextsleep" the
# first sleep is over, and well, when pgrep above says so.
sleep() {
  if [ "$1" = 20 ] && [ "$MODE" = lowdisk ]; then command sleep 0.5
  elif [ "$1 $MODE" = "20 nextsleep" ] && [ ! -e "$REC/asked" ]; then
    bash -c 'note sleeper $$; note watcher $PPID; until [ -e "$REC/asked" ]; do sleep 0.05; done'
  elif [ "$1" = 20 ]; then bash -c 'note sleeper $$; note watcher $PPID; exec sleep 20'; else command sleep "$1"; fi
}
gate="$1"
shift
# Left by a gate that had the same process id.
[ "$MODE" != oldlow ] || : >"$LF_GATE_DIR/low-disk.$$"
source "$gate" --full HEAD
MOCK
START=(env) # what starts the gate
GATE_BASH=bash # the shell that runs it
wait_gate() { # SECONDS: waits for the gate, so long at most; sets rc and out
  local end=$((SECONDS + $1))
  while kill -0 "$GATE_PID" 2>/dev/null; do
    if [ "$SECONDS" -ge "$end" ]; then
      echo "the gate did not end in $1 s" >>"$TMP/out"
      kill -KILL "$GATE_PID" $(noted) 2>/dev/null
      break
    fi
    sleep 0.1
  done
  wait "$GATE_PID" 2>/dev/null
  rc=$?
  GATE_PID=""
  out="$(cat "$TMP/out")"
}
gate() { # MODE: runs a full gate of the toys; sets rc, out and log
  MODE="$1"
  rm -rf "$REC"
  mkdir "$REC"
  "${START[@]}" "$GATE_BASH" "$TMP/runner" "$GATE" >"$TMP/out" 2>&1 <<<"for the gate alone" &
  GATE_PID=$!
  wait_gate 90
  read_log
}
read_log() { # sets log: the step's part of the gate's log
  log="$(sed -n '/^== script-tests: /,/^== script-tests: exit /p' "$(sed -n 's/^gate: .*, log \(.*\.log\)$/\1/p' "$TMP/out")" 2>&1)"
}
all_ran() { # name: each of the five ran, once
  truth "$1" "$([ "$(LC_ALL=C sort "$REC/ran" | tr '\n' ' ')" = "a b c d e " ]; echo $?)" "$(cat "$REC/ran")"
}
gone() { # name, seconds it may take: no process a toy noted still runs
  local left why="" n end=$((SECONDS + $2))
  while :; do
    left="$(noted)"
    [ -n "$left" ] && [ "$SECONDS" -lt "$end" ] || break
    sleep 0.2
  done
  # At once, while they are as they were found.
  # shellcheck disable=SC2086
  [ -z "$left" ] || why="$(facts $left)"
  for n in child hung; do [ -s "$REC/$n.pid" ] || why="$why
the toy never noted: $n"; done
  truth "$1" "$([ -z "$why" ]; echo $?)" "left: $(echo $left)
$why"
}
# A process started with SIGCHLD ignored passes that on, and then the system
# does not keep the exit codes of its children.
NOCHLD=(python3 -I -c 'import os, signal, sys
signal.signal(signal.SIGCHLD, signal.SIG_IGN)
os.execvp(sys.argv[1], sys.argv[1:])')
FAILED_AS='^GATE FAIL [0-9a-f]*: script-tests \[full: --full was given\] ('

start_stop() { # [MODE]: starts a gate whose files run until they are stopped
  MODE="${1:-stop}"
  rm -rf "$REC"
  mkdir "$REC"
  # A process group of its own, signalled whole, as a terminal's Ctrl-C is.
  set -m
  "${START[@]}" bash "$TMP/runner" "$GATE" >"$TMP/out" 2>&1 &
  GATE_PID=$!
  set +m
  await "$REC/hung.pid"
}
await() { # FILE: waits until it holds something; on a busy machine that takes a while
  local n
  for n in $(seq 1 1200); do
    [ ! -s "$1" ] || break
    sleep 0.1
  done
}

no_outcome() { # MODE, what is missing
  gate "$1"
  truth "steps in the mode $1: GATE FAIL names $2" \
    "$([ "$rc" = 1 ] && grep -q "^GATE FAIL [0-9a-f]*: no good outcome on record for $2 \[full: " <<<"$out" && ! grep -q '^GATE PASS' <<<"$out"; echo $?)" "exit $rc, $out"
}

part_proof() {
  # ---- no pass without a whole plan
  gate pass # makes the gate directory
  no_plan() { # MODE, the reason
    gate "$1"
    truth "a plan in the mode $1: GATE FAIL says why, and nothing runs" \
      "$([ "$rc" = 1 ] && grep -q "^GATE FAIL [0-9a-f]*: $2" <<<"$out" && ! grep -q '^GATE PASS' <<<"$out" && [ ! -e "$REC/ran" ]; echo $?)" "exit $rc, $out"
  }
  # Altered on the way; gate-test.sh does the same to each line of a plan.
  for m in empty short unsealed dropped doubled; do
    no_plan "$m" "the plan is not the one that was made: its seal does not fit"
  done
  # Made wrong.
  no_plan bad_tier "the plan is of no known tier: fuller: "
  no_plan bad_lint "the plan does not say what to lint"
  no_plan bad_crates "the plan names no crate to test"
  no_plan bad_files "the plan is a full one and names no script test file"
  gate altered
  truth "a list of files that changes after the plan was made: no pass, or all of them ran" \
    "$(! grep -q '^GATE PASS' <<<"$out" || [ "$(LC_ALL=C sort "$REC/ran" | tr '\n' ' ')" = "a b c d e " ]; echo $?)" "exit $rc, $out, $(cat "$REC/ran")"

  # ---- no pass without a good outcome of each step, and a step that ran nothing
  # has none
  no_outcome none test-count
  no_outcome silent test-count
  no_outcome cargonone test-count
  # A failed test that is counted is no pass, whatever the exit code of its step.
  no_outcome fails_well test-count
  no_outcome docfails_well test-count
  no_outcome fewer script-count
  no_outcome twice script-count
  no_outcome other script-count
  # The step's shell is gone before it could say how the command ended: the exit
  # code 0 that is left is not the command's.
  lost() { # MODE, step, why
    gate "$1"
    truth "an exit code 0 that is not the command's (mode $1): GATE FAIL names the step $2" \
      "$([ "$rc" = 1 ] && grep -q "^GATE FAIL [0-9a-f]*: $2 \[" <<<"$out" && grep -q "^  FAIL  $2$" <<<"$out" &&
        grep -q "^    its exit code 0 does not count: $3" <<<"$out"; echo $?)" "exit $rc, $out"
  }
  # Every step: those of cargo, a function, the runner of the script tests, programs.
  for m in lost_exec lost_exit; do lost "$m" clippy "its shell ended with 0 and did not say"; done
  lost idle script-tests "its shell ended with 0 and did not say"
  for s in config fmt build test doctest paths licences; do LOSE="$s" lost lost_wait "$s" "its shell ended with 0 and says that the command ended with 9"; done
  lost unguarded clippy "it ended with 0, and no guard watched over it"
  # Told to stop, a command that ends with 0 all the same has not ended well.
  gate told
  truth "a step that got TERM and ends with 0: GATE FAIL names the step" \
    "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: clippy \[' <<<"$out"; echo $?)" "exit $rc, $out"
  # bash 3.2 puts a program that is started with `command` in the place of a job's
  # shell, but not in the place of one in parentheses.
  gate lost_command
  truth "a function that calls \`command\` goes on after it, and its own exit code counts" \
    "$([ "$rc" = 1 ] && grep -q '^== clippy: exit 5$' "$(sed -n 's/^gate: .*, log \(.*\.log\)$/\1/p' <<<"$out")" &&
      grep -q '^GATE FAIL [0-9a-f]*: clippy \[' <<<"$out"; echo $?)" "exit $rc, $out"
  # (A newer bash does the same with both, so the words are looked at too.)
  local job
  job="$(sed -n '/^run() {/,/^}$/p' "$GATE" | sed -n '/^  set -m$/,/^  STEP_PID=/p' | grep -v '^  #' | tr -d '\n')"
  truth "... and the job of a step is in parentheses" \
    "$(grep -q '^  set -m  (  .*  ) </dev/null &  STEP_PID=\$!$' <<<"$job"; echo $?)" "$job"
  # What a test prints is not the gate's, nextest's, cargo's or the runner's word.
  no_outcome imitate test-count
  has_not() { truth "$1" "$(! grep -q "$2" <<<"$out"; echo $?)" "$out"; }
  has_not "... and its line of a failed test is not shown as one" "imitated"
  no_outcome imitate_cargo test-count
  no_outcome imitate_fewer script-count
  no_outcome late_words test-count
  gone "... and what clippy left running, which wrote that, is ended" 0
  gate loud
  truth "a failing test that prints a Summary: the numbers are nextest's own" \
    "$([ "$rc" = 1 ] && grep -q '^  tests: 8 passed, 1 failed, 0 ignored' <<<"$out"; echo $?)" "$out"
  gate cargoloud
  truth "without nextest, a test that prints a result: the numbers are the program's own" \
    "$([ "$rc" = 0 ] && grep -q '^  tests: 2 passed, 0 failed, 1 ignored' <<<"$out"; echo $?)" "$out"
  gate pass
  truth "nextest shows nothing of a test that passed, and a failure before the Summary" \
    "$(grep -q -e '--success-output never --failure-output immediate ' "$REC/nextest"; echo $?)" "$(cat "$REC/nextest")"
  # The same for a gate that is wrong itself.
  faulty() { # what is wrong, sed script, what is missing, [MODE]
    local real="$GATE"
    GATE="$TMP/faulty.sh"
    sed "$2" "$real" >"$GATE"
    truth "(a gate with $1 is not the real one)" "$(! cmp -s "$real" "$GATE"; echo $?)"
    no_outcome "${4:-pass}" "$3"
    GATE="$real"
  }
  left_out() { faulty "no step $1" "s/cargo_step [a-z]* $1 /: /; s/^\( *\)step $1 /\1: /" "$2"; }
  for s in fmt clippy paths licences config; do left_out "$s" "$s"; done
  left_out build build
  left_out doctest "test-crates doctest"
  left_out test "test test-count test-crates"
  left_out script-tests "script-tests script-count"
  faulty "one crate for the workspace" '/cargo_step nothing test/s/\$TEST_ARGS/-p lanternfish-core/' test-crates
  faulty "one crate for the doctests" '/cargo_step more doctest/s/\$TEST_ARGS/-p lanternfish-core/' test-crates
  faulty "one crate and no nextest" '/cargo_step more test/s/\$TEST_ARGS/-p lanternfish-core/' "test-count test-crates" cargoloud
  faulty "a filter that the plan does not know" '/cargo_step nothing test/s/\$SAY/$SAY -E x/' test-crates

  # ---- a verdict that cannot be stored is no pass
  HEAD="$(git rev-parse HEAD)"
  unstored() { # MODE
    gate pass # an older pass, which must not stand in for this run's verdict
    [ "$1" != nodir ] || { rm "$LF_GATE_DIR/results/$HEAD"; mkdir "$LF_GATE_DIR/results/$HEAD"; : >"$LF_GATE_DIR/results/$HEAD/x"; }
    rm -f "$LF_GATE_DIR/last-full"
    gate "$1"
    truth "a verdict that cannot be stored (mode $1): blocked, and no pass is on record" \
      "$([ "$rc" = 74 ] && grep -q '^GATE BLOCKED [0-9a-f]*: disk: .*could not be stored' <<<"$out" && ! grep -q '^GATE PASS' <<<"$out" &&
        ! cat "$LF_GATE_DIR/results/$HEAD" 2>/dev/null | grep . >/dev/null && [ ! -e "$LF_GATE_DIR/proof/$HEAD" ] && [ ! -e "$LF_GATE_DIR/last-full" ] &&
        ! ls "$LF_GATE_DIR"/verdict.* >/dev/null 2>&1; echo $?)" "exit $rc, $out"
    rm -rf "${LF_GATE_DIR:?}/results/$HEAD"
  }
  unstored nomv
  unstored halfverdict
  unstored nodir

  # ---- the disk runs low during a step
  LF_GATE_STOP_FREE_GB=1 gate lowdisk
  truth "too little disk during a step: it is stopped, GATE BLOCKED, and no other step runs" \
    "$([ "$rc" = 74 ] && grep -q '^GATE BLOCKED [0-9a-f]*: disk: fell below' <<<"$out" && [ ! -e "$REC/ran" ]; echo $?)" "exit $rc, $out"
  gone "... and nothing of the step is left" 0

  # ---- side by side, and read as if one after another
  gate meet
  truth "the first file can meet the last: they run side by side" \
    "$([ "$rc" = 0 ] && grep -q '^GATE PASS [0-9a-f]* \[full: --full was given\] (' <<<"$out"; echo $?)" "$out
  $log"
  all_ran "every file ran, once"
  want="-- eval/test_a.py
a: first line
$(printf '%070000d' 0)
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
  truth "a file may take an hour" "$(grep -q '^python3 -I - [0-9]* 3600 ' "$REC/runner.starts"; echo $?)" "$(cat "$REC/runner.starts")"
  jobs="$(python3 -I -c 'import os
print(max(2, (len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else os.cpu_count()) // 2))')"
  truth "half as many at once as there are CPUs, at least two" "$(grep -q "^--- 5 files, $jobs at a time, " <<<"$log"; echo $?)" "$log"
  took="$(sed -n 's/^--- 5 files, .* at a time, \([0-9]*\) s$/\1/p' <<<"$log")"
  truth "the runner does not wait for files that have ended" "$([ "${took:-99}" -lt 15 ]; echo $?)" "$log"
  truth "a temporary directory that a file leaves is removed" \
    "$([ "$(wc -l <"$REC/left")" -eq 3 ] && ! xargs ls -d <"$REC/left" >/dev/null 2>&1; echo $?)" "$(cat "$REC/left")"
  START=(python3 -I -c 'import os, signal, sys
signal.signal(signal.SIGTERM, signal.SIG_IGN)
os.execvp(sys.argv[1], sys.argv[1:])')
  gate pass
  truth "a gate that ignores TERM: when it has ended, so have its watcher of the disk and that one's sleep" \
    "$([ "$rc" = 0 ] && [ -s "$REC/watcher.pid" ] && [ -z "$(noted)" ]; echo $?)" "exit $rc, left: $(noted), $out"
  START=(env)

  # ---- the limit
  export LF_GATE_SCRIPT_JOBS=2
  gate count
  truth "a limit of two: never more than two at once, and two are" \
    "$([ "$rc" = 0 ] && [ "$(sort -n "$REC/seen" | tail -1)" = 2 ]; echo $?)" "$(cat "$REC/seen" 2>&1)"
  all_ran "... and every file still ran, once"
  unset LF_GATE_SCRIPT_JOBS

  for v in 0 -1 2.5 two; do
    LF_GATE_SCRIPT_JOBS=$v gate pass
    truth "a limit of $v is refused, and nothing runs" \
      "$([ "$rc" = 2 ] && grep -q "LF_GATE_SCRIPT_JOBS is not a whole number of at least 1: $v" <<<"$out" && [ ! -e "$REC/ran" ]; echo $?)" "$out"
    LF_GATE_SCRIPT_S=$v gate pass
    truth "... and so is a time limit of $v" \
      "$([ "$rc" = 2 ] && grep -q "LF_GATE_SCRIPT_S is not a whole number of at least 1: $v" <<<"$out" && [ ! -e "$REC/ran" ]; echo $?)" "$out"
  done

  # ---- one failure among them fails the gate
  gate fail
  truth "one file that fails, the others passing: GATE FAIL names the step" \
    "$([ "$rc" = 1 ] && grep -q "$FAILED_AS" <<<"$out"; echo $?)" "$out"
  truth "... the log says which file, and with what exit" \
    "$(grep -q '^--- ops/x/b-test.sh: exit 3' <<<"$log" && grep -q '^--- failed: ops/x/b-test.sh$' <<<"$log"; echo $?)" "$log"
  all_ran "... and the others still ran"

  gate killed
  truth "a file killed by a signal fails the gate" "$([ "$rc" = 1 ] && grep -q "$FAILED_AS" <<<"$out"; echo $?)" "$out"
  truth "... the log says so" "$(grep -q '^--- ops/x/b-test.sh: exit 137' <<<"$log"; echo $?)" "$log"
  all_ran "... and the others still ran"

  # A pass needs proof: no exit code is not exit 0.
  gate unproven
  truth "a file whose exit code nobody saw fails the gate" "$([ "$rc" = 1 ] && grep -q "$FAILED_AS" <<<"$out"; echo $?)" "$out"
  truth "... the log says so" \
    "$(grep -q '^--- ops/x/b-test.sh: no exit code' <<<"$log" && grep -q '^--- failed: ops/x/b-test.sh$' <<<"$log"; echo $?)" "$log"
  all_ran "... and the others still ran"
  gone "... and what it left running is stopped" 0

  START=("${NOCHLD[@]}")
  for m in fail killed; do
    gate "$m"
    truth "SIGCHLD ignored, a file in the mode $m: GATE FAIL names the step" \
      "$([ "$rc" = 1 ] && grep -q "$FAILED_AS" <<<"$out"; echo $?)" "$out"
    truth "... and the log the file" "$(grep -q '^--- failed: ops/x/b-test.sh$' <<<"$log"; echo $?)" "$log"
  done
  gate pass
  truth "SIGCHLD ignored, no file fails: GATE PASS" "$([ "$rc" = 0 ] && grep -q '^GATE PASS ' <<<"$out"; echo $?)" "$out"
  START=(env)
}

part_found() {
  local head f v
  # ---- a program that ends before its last test
  for v in cargoexit cargofew cargomute docexit; do no_outcome "$v" test-count; done
  truth "... and the gate names the program" "$(grep -q '^  no proof: a ended before its last test' <<<"$out"; echo $?)" "$out"
  gate cargoexit
  truth "... with cargo test too, and no other" "$([ "$(grep '^  no proof: ' <<<"$out")" = \
    "  no proof: tests/b.rs (target/debug/deps/a-1) ended before its last test, or does not say what it ran" ]; echo $?)" "$out"
  # ---- nextest: the Summary, the report and the tests that were to start agree
  for v in short_start short_summary early_summary short_report no_report exits; do no_outcome "$v" test-count; done

  # ---- another nextest than the pinned one
  for v in "0.9.154 (9849ad241 2026-12-14)" 0.9.152-rc.1 0.9.15 0.9.1520 ""; do
    TOY_NEXTEST="$v " gate pass
    truth "a cargo-nextest that says '$v': GATE FAIL names the pinned one, and nothing runs" \
      "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: cargo-nextest is not the pinned 0.9.152 but ' <<<"$out" &&
        ! grep -q '^GATE PASS' <<<"$out" && [ ! -e "$REC/nextest" ] && [ ! -e "$REC/ran" ]; echo $?)" "$out"
  done

  # ---- tests that skip themselves
  gate skips
  truth "tests that pass and skipped themselves are counted in the verdict" \
    "$([ "$rc" = 0 ] && grep -q '^GATE PASS [0-9a-f]* \[full: --full was given; skipped themselves: 1 tests, 5 checks of the script tests\] (' <<<"$out"; echo $?)" "$out"
  truth "... and named above it" "$([ "$(sed -n '/^  passed, but skipped/,/^GATE PASS/p' <<<"$out" | sed '$d')" = "  passed, but skipped themselves or a part:
    toy::a t1: skipped: set LANTERNFISH_X to run this
    eval/test_a.py: OK (skipped=2)
    scripts/c-test.sh: skip the other half: no such tool
    scripts/d-test.sh: skip the other half: no such tool
    scripts/e-test.sh: skip the other half: no such tool" ]; echo $?)" "$out"
  truth "... and are in the record beside the pass" "$(grep -q '^allowed=.*skipped themselves: 1 tests' "$LF_GATE_DIR/proof/$(git rev-parse HEAD)"; echo $?)"
  # In each of the ways in which the tests of this repository say it.
  cat >"$TMP/words.py" <<'PY'
import re, sys
line = re.search(r"^SKIP = (.*)$", open(sys.argv[1]).read(), re.M)[1]
SKIP = eval(line, {"re": re})
said = ["skipped: set X to run the test", "skipping: zoekt binaries not installed", "skip: no T0 manifest at /x",
        "SKIPPED: RE2 gate needs X", "X not set; skipping", "no absolute git on this host (x): skipped",
        "the test directory's group is 0: group case skipped", "the remedy is not run: x",
        "a_test: NOT CHECKED, this system has no unprivileged mounts"]
other = ["skipped = {}", "search says: skipped = 3", "test skips_nothing ... ok", "3 rows skipped", "not set"]
sys.exit([l for l in said if not SKIP.match(l)] + [l for l in other if SKIP.match(l)] or 0)
PY
  out="$(python3 -I "$TMP/words.py" "$GATE" 2>&1)"
  truth "the words by which a test says that it skipped itself are known" "$?" "$out"
  gate cargoloud
  truth "without nextest the verdict says that they are not named" \
    "$([ "$rc" = 0 ] && grep -q '^GATE PASS .*; cargo-nextest absent, .* none that skips itself is named\]' <<<"$out"; echo $?)" "$out"

  # ---- another clone uses the same gate directory
  head="$(git rev-parse HEAD)"
  git clone -q "$TMP/repo" "$TMP/clone"
  cd "$TMP/clone" || exit 1
  gate where
  truth "a gate of another clone in the same gate directory: the worktree is that clone's" \
    "$([ "$rc" = 0 ] && [ "$(cat "$REC/repository")" = "$(cd .git && pwd -P)" ]; echo $?)" "$(cat "$REC/repository") $out"
  cd "$TMP/repo" || exit 1
  gate where
  truth "... and then again the first one's" \
    "$([ "$rc" = 0 ] && [ "$(cat "$REC/repository")" = "$(cd .git && pwd -P)" ]; echo $?)" "$(cat "$REC/repository") $out"
  git worktree add -q --detach "$TMP/beside" HEAD
  cd "$TMP/beside" || exit 1
  gate where
  truth "... a worktree of the same clone is no other clone" "$([ "$rc" = 0 ] && ! grep -q 'made anew' <<<"$out"; echo $?)" "$out"
  cd "$TMP/repo" || exit 1
  truth "the path check does not go by the machine's git attributes" "$([ "$(cat "$REC/paths.attr")" = 1 ]; echo $?)"

  # ---- main moves while the gate runs
  git checkout -q -b other main && git commit -q --allow-empty -m "another lane"
  git checkout -q -b mine main && git commit -q --allow-empty -m "this lane"
  gate moves
  git branch -q -f main "$head"
  truth "main moves on during the run: the verdict says so" \
    "$([ "$rc" = 0 ] && grep -q "^GATE PASS .*; main moved to $(git rev-parse --short other) during the run: merge main and gate again\]" <<<"$out"; echo $?)" "$out"
  git checkout -q main
  truth "(all of one commit)" "$([ "$(git rev-parse HEAD)" = "$head" ]; echo $?)"
  for v in 08 -1 day; do
    LF_GATE_FULL_EVERY_H=$v gate pass
    truth "a full gate every '$v' hours is refused" "$([ "$rc" = 2 ] && [ ! -e "$REC/ran" ]; echo $?)" "$out"
  done
  LF_GATE_DIR=gate gate pass
  truth "a gate directory that is not an absolute path is refused" "$([ "$rc" = 2 ] && [ ! -e gate ] && [ ! -e "$REC/ran" ]; echo $?)" "$out"
}

part_limits() {
  # ---- the time limit
  export LF_GATE_SCRIPT_S=2
  gate hang
  truth "a file that hangs is stopped at the limit and fails the gate" \
    "$([ "$rc" = 1 ] && grep -q "$FAILED_AS" <<<"$out"; echo $?)" "$out"
  truth "... the log says so, after what the file had written" \
    "$(sed -n '/^b: out$/,/^--- /p' <<<"$log" | grep '^--- ops/x/b-test.sh: stopped: still running after 2 s' >/dev/null; echo $?)" "$log"
  all_ran "... and the others still ran"
  gone "... and nothing of it is left, though deaf to TERM" 0
  gate slow
  truth "a file stopped at the limit has time to clean up" "$([ "$rc" = 1 ] && [ -e "$REC/tidied" ]; echo $?)" "$out
  $log"
  LF_GATE_SCRIPT_JOBS=2 LF_GATE_SCRIPT_S=4 gate late
  truth "a file that ended well while the runner stopped another: exit 0, though seen after the limit" \
    "$(grep -q '^--- ops/x/b-test.sh: stopped: ' <<<"$log" && grep -q '^--- scripts/c-test.sh: exit 0 ' <<<"$log" && grep -q '^--- failed: ops/x/b-test.sh$' <<<"$log"; echo $?)" "$log"
  unset LF_GATE_SCRIPT_S

  gate leave
  truth "a file that passes and leaves a job running: GATE PASS" "$([ "$rc" = 0 ] && grep -q '^GATE PASS ' <<<"$out"; echo $?)" "$out"
  gone "... and the job is ended" 0

  # ---- the runner itself is told to stop: what did not run to its end is no pass
  LF_GATE_SCRIPT_JOBS=1 gate between
  truth "the runner is stopped before the next file: GATE FAIL" "$([ "$rc" = 1 ] && grep -q "$FAILED_AS" <<<"$out"; echo $?)" "$out
  $log"
  truth "... and the log says of each other file that it did not run" \
    "$([ "$(grep -c '^--- [^ ]*: not run (0 s)$' <<<"$log")" -ge 3 ] && [ "$(grep -c '^-- ' <<<"$log")" -eq 5 ]; echo $?)" "$log"

  # ---- a name that the shell would split or expand
  git checkout -q -b names
  for f in "scripts/c-test.sh scripts/c-test.sh" "scripts/[c]-test.sh" "ops/a b/x-test.sh" "ops/test-a b.sh" "eval/test_a b.py"; do
    mkdir -p "$(dirname "$f")"
    echo 'exit 1' >"$f"
    git add . && git commit -q -m "$f"
    gate pass
    truth "a test file named '$f' is refused, and nothing runs" \
      "$([ "$rc" = 1 ] && grep -qF "GATE FAIL $(git rev-parse --short HEAD): the path of a script test file" <<<"$out" && [ ! -e "$REC/ran" ]; echo $?)" "$out"
    git reset -q --hard main
  done
  git rm -q -r eval ops scripts/*-test.sh && git commit -q -m none
  gate pass
  truth "a full gate that finds no script test file fails" "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: the plan is a full one and names no script test file' <<<"$out"; echo $?)" "$out"
  git checkout -q main
}

part_stop() {
  # ---- a gate stopped while they run
  stopped() { # SIGNAL, "-" for the whole group or "" for the gate alone, more signals after it: the first at once
    local s began
    start_stop
    began=$SECONDS
    kill -"$1" -- "$2$GATE_PID"
    for s in ${3:-}; do
      kill -"$s" -- "$2$GATE_PID" 2>/dev/null
      sleep 0.3
    done
    wait_gate 30
    truth "$1${3:+ $3} to the gate${2:+ and its group} while the files run: it stops, before the 15 s are over" \
      "$([ "$rc" = 130 ] && [ $((SECONDS - began)) -lt 15 ]; echo $?)" "exit $rc after $((SECONDS - began)) s, $out"
    gone "... and when it has ended, nothing of theirs is left" 0
    truth "... every shell of the file removed its own temporary directory" "$(! ls -d "$REC"/own.* >/dev/null 2>&1; echo $?)"
    truth "... and its child got the TERM too" "$([ -e "$REC/told" ]; echo $?)"
    truth "... the lock is given back, and no verdict is recorded" \
      "$([ ! -e "$LF_GATE_DIR/lock" ] && ! grep -q '^GATE ' "$TMP/out"; echo $?)" "$out"
  }
  stopped INT -
  stopped INT - "INT INT"
  stopped TERM -
  LF_GATE_SCRIPT_JOBS=1 stopped TERM ""
  truth "... and no other file was started" "$([ "$(cat "$REC/ran")" = b ]; echo $?)" "$(cat "$REC/ran")"
  stopped HUP -
  stopped HUP ""
  stopped TERM "" "TERM HUP INT TERM"

  # The runner alone is told, when only one file still runs.
  start_stop
  for _ in $(seq 1 200); do [ "$(wc -l <"$REC/ran")" -lt 5 ] || break; sleep 0.1; done
  sleep 1
  kill -TERM $(cat "$REC/runner")
  began=$SECONDS
  wait_gate 30
  read_log
  truth "the runner is stopped while one file runs: GATE FAIL without waiting for a KILL, and the log says so" \
    "$([ "$rc" = 1 ] && [ $((SECONDS - began)) -lt 10 ] && grep -q "$FAILED_AS" <<<"$out" && grep -q '^--- failed: ops/x/b-test.sh$' <<<"$log"; echo $?)" "$out
  $log"
  gone "... and nothing of it is left" 0

  # KILL to the group: the gate cannot tell the runner, which is not in it.
  start_stop
  kill -KILL -- "-$GATE_PID"
  wait_gate 30
  gone "KILL to the gate's group: its files are ended too" 2
  rm -rf "$LF_GATE_DIR/lock"
  start_stop hang
  kill -KILL -- "-$GATE_PID"
  wait_gate 30
  gone "... at once, though deaf to TERM: not after the ten seconds" 5
  rm -rf "$LF_GATE_DIR/lock"

  gate plan
  truth "a gate stopped while it makes its plan leaves nothing of the run" \
    "$([ "$rc" = 130 ] && [ -e "$REC/planned" ] && ! ls "$LF_GATE_DIR" | grep -E '[.][0-9]+$'; echo $?)" "exit $rc, $out, $(ls "$LF_GATE_DIR")"

  # ---- a gate that ignores HUP, as under nohup, goes on after one
  START=(python3 -I -c 'import os, signal, sys
signal.signal(signal.SIGHUP, signal.SIG_IGN)
os.execvp(sys.argv[1], sys.argv[1:])')
  start_stop hold
  START=(env)
  kill -HUP -- "-$GATE_PID"
  sleep 0.5
  : >"$REC/go"
  wait_gate 90
  truth "HUP to the group of a gate that ignores it: it goes on, GATE PASS" \
    "$([ "$rc" = 0 ] && grep -q '^GATE PASS ' <<<"$out"; echo $?)" "exit $rc, $out"
  all_ran "... and every file ran, once"

  # ---- the shells of the installer's test: its own driver, with a toy in
  # place of the tests
  mkdir -p "$TMP/inst/ops/install"
  toy="$TMP/inst/ops/install/install-test.sh"
  {
    sed '/^FAILS=0 CHECKS=0$/,$d' "$INSTALL_TEST"
    cat <<'SH'
if [ "$MODE" = stop ]; then
  set -m
  (trap '' TERM; while :; do mkdir -p "$TMP/x/$RANDOM"; sleep 0.01; done) &
  note "job$$" $!
  set +m
  rm() { sleep 1; command rm "$@"; } # later than the clean-up of the test above
  note "run$$" $$
  sleep 300
fi
echo "toy: under ${SHELLS[*]}"
if [ "${SHELLS[0]}" = "/bin/bash --posix" ]; then
  end() { echo "install-test.sh: $1 checks, $2 failed (shells: ${SHELLS[*]})"; exit "$3"; }
  case "$MODE" in
    fail) exit 3 ;;
    killed) kill -KILL $$ ;;
    unproven) exit 0 ;;
    late) end 5 0 3 ;;
    checks) end 5 2 0 ;;
    nothing) end 0 0 0 ;;
  esac
fi
echo "install-test.sh: 5 checks, 0 failed (shells: ${SHELLS[*]})"
SH
  } >"$toy"
  inst() { # MODE, what starts it: sets rc and out
    local m="$1"
    shift
    out="$(MODE="$m" "$@" bash "$toy" 2>&1)" && rc=0 || rc=$?
  }
  inst pass env
  truth "the installer's test: every shell passes" \
    "$([ "$rc" = 0 ] && grep -q '^install-test.sh: passed under all [2-4] shells$' <<<"$out"; echo $?)" "$out"
  truth "... and the output of each is shown" \
    "$(grep -qx 'toy: under /bin/sh' <<<"$out" && grep -qx 'toy: under /bin/bash --posix' <<<"$out"; echo $?)" "$out"
  # (late: exit 3 after the last line; checks: "2 failed"; nothing: "0 checks")
  for m in fail killed unproven late checks nothing; do
    inst "$m" env
    truth "... one shell in the mode $m: it fails and names the shell" \
      "$([ "$rc" = 1 ] && grep -q '^install-test.sh: FAILED under /bin/bash --posix (' <<<"$out"; echo $?)" "$out"
  done
  for m in fail killed; do
    inst "$m" "${NOCHLD[@]}"
    truth "... the same with SIGCHLD ignored, in the mode $m" \
      "$([ "$rc" = 1 ] && grep -q '^install-test.sh: FAILED under /bin/bash --posix (' <<<"$out"; echo $?)" "$out"
  done
  # Stopped twice while its runs clean up, which takes them a second each: they
  # finish, the job of each is stopped, though deaf to TERM and still writing,
  # and nothing is left.
  rm -rf "$REC"
  mkdir -p "$REC/tmp" "$TMP/slowrm"
  printf '#!/bin/sh\nsleep 1\nexec %s "$@"\n' "$(command -v rm)" >"$TMP/slowrm/rm"
  chmod +x "$TMP/slowrm/rm"
  set -m
  MODE=stop TMPDIR="$REC/tmp" PATH="$TMP/slowrm:$PATH" bash "$toy" >"$TMP/out" 2>&1 &
  GATE_PID=$!
  set +m
  until [ "$(ls "$REC"/*.pid 2>/dev/null | wc -l)" -ge 4 ] || ! kill -0 "$GATE_PID" 2>/dev/null; do sleep 0.1; done
  sleep 1
  kill -TERM -- "-$GATE_PID"
  sleep 0.5
  kill -TERM -- "-$GATE_PID" 2>/dev/null
  wait_gate 30
  truth "the installer's test stopped twice: nothing is left of its runs, no process and no directory" \
    "$([ "$rc" = 143 ] && [ -z "$(noted)" ] && [ -z "$(ls "$REC/tmp")" ]; echo $?)" "exit $rc, $out
  $(noted; ls "$REC/tmp")"
}

part_deep() {
  # ---- a gate stopped in any other step: all that the step started ends,
  # however deep, and nothing else gets a signal: not a process beside the gate,
  # nor one that the gate's process started before it was the gate.
  python3 -I "$TMP/foreign.py" "$TMP/foreign.pid1" >/dev/null 2>&1 &
  disown
  export FOREIGN="$TMP/foreign.pid2"
  deep_stop() { # STEP SIGNAL [MODE]
    local began
    START=(bash -c 'python3 -I "$TMP/foreign.py" "$FOREIGN" >/dev/null 2>&1 & exec "$@"' _ env "DEEP_IN=$1")
    start_stop "${3:-deep}"
    START=(env)
    await "$FOREIGN"
    truth "(the step $1 runs, with all its processes)" "$([ "$(noted | wc -l)" -ge 6 ]; echo $?)" "$(ls "$REC"; cat "$TMP/out")"
    # A process deaf to TERM gets its KILL after 10 s. A slow machine needs some
    # more for the rest, but less than the 20 s that the step's first process has.
    began=$SECONDS
    kill -"$2" "$GATE_PID"
    wait_gate 40
    truth "$2 to the gate in the step $1${3:+ ($3)}: it stops" \
      "$([ "$rc" = $([ "$2" = KILL ] && echo 137 || echo 130) ] && [ $((SECONDS - began)) -lt "$([ -n "${3:-}" ] && echo 20 || echo 9)" ]; echo $?)" "exit $rc after $((SECONDS - began)) s, $out"
    # (The watcher of the disk sees that a killed gate is gone when it looks again.)
    [ "$2" != KILL ] || rm -f "$REC"/watcher.pid* "$REC"/sleeper.pid*
    gone "... and nothing of the step is left, however deep" "$([ "$2" = KILL ] && echo 5 || echo 0)"
    truth "... nothing that is not its own got a signal" \
      "$([ -s "$FOREIGN" ] && kill -0 $(cat "$TMP/foreign.pid1") $(cat "$FOREIGN") && ! ls "$TMP"/foreign.*.hit >/dev/null 2>&1; echo $?)" "$(ls "$TMP")"
    if [ "$2" = KILL ]; then rm -rf "$LF_GATE_DIR/lock"; else
      truth "... and the lock is given back" "$([ ! -e "$LF_GATE_DIR/lock" ]; echo $?)"
    fi
    kill -KILL "$(cat "$FOREIGN")"
    rm -f "$FOREIGN"
  }
  deep_stop clippy TERM
  deep_stop clippy TERM deepdeaf
  deep_stop test INT
  deep_stop paths HUP
  deep_stop clippy KILL
  START=(env DEEP_IN=clippy)
  gate deepend
  START=(env)
  truth "a step that ends well and leaves processes: GATE PASS" "$([ "$rc" = 0 ] && grep -q '^GATE PASS ' <<<"$out"; echo $?)" "$out"
  gone "... and they are ended" 0
  # The guard itself is killed: the gate still ends the step's group.
  START=(env DEEP_IN=clippy)
  start_stop deep
  START=(env)
  kill -KILL $(pgrep -P "$GATE_PID" python3)
  kill -TERM "$GATE_PID"
  wait_gate 30
  truth "TERM to a gate whose guard was killed: it stops, and the step's own group is gone" \
    "$([ "$rc" = 130 ] && ! noted | grep -x -e "$(cat "$REC/child.pid")" -e "$(cat "$REC/hung.pid")" >/dev/null; echo $?)" "exit $rc, $out"
  for p in $(noted); do kill -KILL "$p"; done
}

part_faults() {
  # ---- an older pass does not outlast a run that fails before its first step
  local head
  head="$(git rev-parse HEAD)"
  gate pass
  truth "(a pass is on record)" "$([ "$rc" = 0 ] && [ -s "$LF_GATE_DIR/results/$head" ] && [ -s "$LF_GATE_DIR/proof/$head" ]; echo $?)" "$out"
  gate nocheckout
  truth "a commit that cannot be checked out: GATE FAIL" "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: could not check the commit out' <<<"$out"; echo $?)" "$out"
  truth "... and no older pass is on record" "$([ ! -e "$LF_GATE_DIR/results/$head" ] && [ ! -e "$LF_GATE_DIR/proof/$head" ]; echo $?)"

  # ---- what a killed run left in the worktree does not stop the next one
  local left wt="$LF_GATE_DIR/wt"
  gate pass
  for left in index.lock HEAD.lock "no .git" "a .git of nothing" "a file in its place" locked; do
    case "$left" in
      *.lock) : >"$(git -C "$wt" rev-parse --absolute-git-dir)/$left" ;;
      no*) mv "$wt/.git" "$TMP/old.git" ;;
      "a .git"*) echo broken >"$wt/.git" ;;
      "a file"*) mv "$wt" "$TMP/old.wt" && : >"$wt" ;;
      locked) git worktree lock "$wt" && mv "$wt" "$TMP/older.wt" ;; # as one is while git makes it
    esac
    gate pass
    truth "a worktree with $left: made anew, GATE PASS" "$([ "$rc" = 0 ] && [ -e "$wt/.git" ]; echo $?)" "$out"
  done

  # ---- a step that reads the terminal
  START=(python3 -I -c 'import os, pty, sys
pid, fd = pty.fork()
if pid == 0:
    os.execvp(sys.argv[1], sys.argv[1:])
while True:
    try:
        data = os.read(fd, 4096)
    except OSError:
        break
    if not data:
        break
    os.write(1, data.replace(b"\r", b""))
sys.exit(os.WEXITSTATUS(os.waitpid(pid, 0)[1]))')
  gate tty
  START=(env)
  truth "a step that reads /dev/tty fails, a function or a program, and the gate does not wait for it" \
    "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: clippy paths \[' <<<"$out"; echo $?)" "exit $rc, $out"
  rm -rf "$LF_GATE_DIR/lock"

  # ---- what a step gets, and what it does not
  START=(env GATE_RUN_MARK=:outer: NEXTEST_PROFILE=other NEXTEST_RETRIES=3 RUSTFLAGS=--cfg=x RUSTDOC=true
    RUSTUP_TOOLCHAIN= CARGO_BUILD_TARGET=x CARGO_ALIAS_NEXTEST=version CARGO_TARGET_X_RUNNER=true CARGO_BUILD_JOBS=2)
  gate pass
  START=(env)
  truth "the caller's settings for nextest, cargo, rustc and rustup do not reach a step" \
    "$([ "$rc" = 0 ] && ! grep -E '^(NEXTEST_|RUSTFLAGS|RUSTDOC|RUSTUP_TOOLCHAIN|CARGO_BUILD_TARGET|CARGO_ALIAS|CARGO_TARGET_X)' "$REC/step.env" >/dev/null; echo $?)" "$out
$(grep -E '^(NEXTEST|RUST|CARGO)' "$REC/step.env")"
  truth "... but for what changes no test" "$(grep -qx CARGO_BUILD_JOBS=2 "$REC/step.env"; echo $?)"
  truth "a step of a gate that is itself in a step has the marks of both" \
    "$(grep -q '^GATE_RUN_MARK=:outer:.*:[0-9.]*:$' "$REC/step.env"; echo $?)" "$(grep GATE_RUN "$REC/step.env")"
  truth "each step has 20 s to end after TERM" \
    "$([ "$(wc -l <"$REC/guards")" -ge 6 ] && ! grep -v ' 0 20$' "$REC/guards"; echo $?)" "$(cat "$REC/guards")"
  truth "nextest is told to leave no test out, to retry none, and to read no configuration of the user's" \
    "$(grep -q -e '--user-config-file none --profile default --ignore-default-filter --retries 0 ' "$REC/nextest"; echo $?)" "$(cat "$REC/nextest")"
  gate oldlow
  truth "a mark of low disk that an older gate left is not this run's" "$([ "$rc" = 0 ]; echo $?)" "$out"

  gate slowkill
  truth "the sleep of the disk's watcher takes a moment to die: the gate waits for that" \
    "$([ "$rc" = 0 ] && [ -s "$REC/sleeper.pid" ] && [ -z "$(noted)" ]; echo $?)" "exit $rc, left: $(noted), $out"

  gate nextsleep
  truth "the watcher's sleep is over just when the gate ends: no next one outlives the gate" \
    "$([ "$rc" = 0 ] && [ -e "$REC/asked" ] && [ -s "$REC/sleeper.pid" ] && [ -z "$(noted)" ]; echo $?)" "exit $rc, left: $(facts $(noted)), $out"

  # ---- the start of a step
  gate nogo
  truth "a step whose file go cannot be written fails, and does not run" \
    "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: build test ' <<<"$out" && [ ! -e "$REC/nextest" ]; echo $?)" "$out"
  gate early
  truth "TERM while a step is being started stops the gate" \
    "$([ "$rc" = 130 ] && [ ! -e "$REC/nextest" ] && [ ! -e "$LF_GATE_DIR/lock" ]; echo $?)" "exit $rc, $out"

  # ---- a stopped gate keeps what the step had written
  START=(env DEEP_IN=paths)
  start_stop deep
  START=(env)
  kill -TERM "$GATE_PID"
  wait_gate 40
  local file
  file="$(sed -n 's/^gate: .*, log \(.*\.log\)$/\1/p' "$TMP/out")"
  truth "(the gate is stopped in its step paths)" "$([ "$rc" = 130 ]; echo $?)" "$out"
  truth "... and its log has the output of the steps before, once" "$([ "$(grep -c '^clippy: words of its own$' "$file")" = 1 ]; echo $?)" "$(cat "$file")"
  truth "... and that of the one that was stopped" "$(grep -q '^deep: words of its own$' "$file"; echo $?)" "$(cat "$file")"

  # ---- the gate and its guard are killed: the runner of the files ends them
  start_stop hang
  local guard
  guard="$(pgrep -P "$GATE_PID" -f 'signal, subprocess, sys, time')" # not the runner: that one reads its program
  truth "(the guard is found)" "$([ "$(wc -w <<<"$guard")" -eq 1 ]; echo $?)" "$guard"
  kill -KILL $guard "$GATE_PID"
  wait_gate 30
  # (The watcher of the disk sees that the gate is gone when it looks again.)
  rm -f "$REC"/watcher.pid* "$REC"/sleeper.pid*
  gone "KILL to the gate and its guard: the runner of the files ends them, though deaf to TERM" 10
  rm -rf "$LF_GATE_DIR/lock"
}

part_tree() {
  # ---- the tree that the steps see is the commit's
  local names head f g v keep
  printf '/out/\n*.o\n' >.gitignore
  echo '# lock' >Cargo.lock
  echo 'a note' >eval/note.txt
  git add . && git commit -q -m "a lock"
  echo '# later' >>eval/test_a.py
  git add . && git commit -q -m later
  head="$(git rev-parse HEAD)"
  gate pass
  truth "(the toys pass)" "$([ "$rc" = 0 ]; echo $?)" "$out"
  tree() { # MODE, what the step does, the files that are named
    gate "tree_$1"
    truth "a step that $2: GATE FAIL names $3, and it is stored" \
      "$([ "$rc" = 1 ] && grep -q "^GATE FAIL [0-9a-f]*: tree \[full: .*; not the commit's: $3\] (" <<<"$out" &&
        grep -q "^GATE FAIL .*; not the commit's: $3\]" "$LF_GATE_DIR/results/$head" && [ ! -e "$LF_GATE_DIR/proof/$head" ]; echo $?)" "exit $rc, $out"
  }
  tree edit "edits a source" eval/test_a.py
  tree lock "writes the lock file" Cargo.lock
  tree older "checks out the commit before" "HEAD, eval/test_a.py, eval/test_a.py"
  tree there "checks that out and comes back" eval/test_a.py
  tree marked "marks a file skip-worktree and edits it" eval/test_a.py
  tree cached "edits a file and keeps its size and time" eval/test_a.py
  tree back "edits a file and puts it back" eval/test_a.py
  tree moved "moves a file away and back, with another in its place meanwhile" eval/test_a.py
  tree moved_dir "does that with a directory" "[.]/, eval/"
  tree touched "edits a file, puts its words back and gives it the time that it had" eval/test_a.py
  tree came "makes a file and removes it" eval/
  tree link_dir "puts a link in a directory's place" "eval/.*"
  tree mode "changes a mode" eval/test_a.py
  tree gone "removes a file" eval/note.txt
  tree link "puts a link in a file's place" eval/note.txt
  tree index "takes a file out of the index" eval/test_a.py
  tree new "leaves a new file" eval/new.py
  tree repo "leaves a repository" eval/repo/
  tree hidden "leaves files that ignore themselves" eval/new/.gitignore
  gate tree_ignored
  truth "a step that leaves a file which the commit's .gitignore names: GATE PASS" "$([ "$rc" = 0 ]; echo $?)" "$out"
  gate tree_ignored_dir
  truth "... also beside files of the commit" "$([ "$rc" = 0 ]; echo $?)" "$out"
  gate tree_ignored
  truth "... and it is gone in the next run" "$(gate pass; [ "$rc" = 0 ] && [ ! -e "$LF_GATE_DIR/wt/out" ]; echo $?)"

  # What git leaves alone at the checkout.
  for v in skip-worktree assume-unchanged; do
    echo "exit 1 # $v" >scripts/c-test.sh
    git add . && git commit -q -m "a test that fails"
    gate pass
    git -C "$LF_GATE_DIR/wt" update-index "--$v" scripts/c-test.sh
    git show "$head:scripts/c-test.sh" >"$LF_GATE_DIR/wt/scripts/c-test.sh"
    gate pass
    truth "a file marked $v that the checkout leaves as it was: no pass of the commit" \
      "$(! grep -q '^GATE PASS' <<<"$out" && [ "$rc" = 1 ]; echo $?)" "$out"
    # (git may write an assume-unchanged file anew, and then its test fails.)
    [ "$v" = skip-worktree ] || continue
    truth "... the file is named, stored too, and no step ran" \
      "$(grep -q '^GATE FAIL [0-9a-f]*: tree: .* is not the commit: scripts/c-test.sh; ' "$LF_GATE_DIR/results/$(git rev-parse HEAD)" && [ ! -e "$REC/step.env" ]; echo $?)" "$out"
    gate pass
    truth "... and the next run tests the commit" "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: script-tests \[' <<<"$out"; echo $?)" "$out"
  done
  git reset -q --hard "$head"
  printf '#!/bin/sh\necho x >>eval/test_a.py\necho x >more\necho >"%s/.git/hook-ran"\n' "$PWD" >.git/hooks/post-checkout
  chmod +x .git/hooks/post-checkout
  for v in "a new worktree" "the worktree of a run before"; do
    [ "$v" != "a new worktree" ] || mv "$LF_GATE_DIR/wt" "$TMP/used.wt"
    gate pass
    truth "a hook that would change the checkout, in $v: it does not run" \
      "$([ "$rc" = 0 ] && [ ! -e .git/hook-ran ]; echo $?)" "$out"
    [ "$v" = "a new worktree" ] || continue
    git -c core.hooksPath=/dev/null checkout -q --detach "$head~1" && gate pass # so that the next has something to check out
    git -c core.hooksPath=/dev/null checkout -q -f main
  done
  rm .git/hooks/post-checkout
  git checkout -q -f main && git clean -qfd
  mkdir "$TMP/bad" && cp eval/test_a.py "$TMP/bad/"
  # A replacement: the same id, and another commit.
  git checkout -q -b replaced
  echo 'exit 1' >scripts/c-test.sh
  git add . && git commit -q -m "a test that fails"
  git replace HEAD main
  gate pass
  truth "a commit that git replace shows as another is tested as it is: GATE FAIL" \
    "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: script-tests \[' <<<"$out"; echo $?)" "$out"
  git replace -d HEAD >/dev/null
  git checkout -q -f main

  # ---- the build cache
  cached() { # NAME, "stay" or "go": whether the builds that are there stay
    gate pass
    truth "$1: the builds $2, the workspace's and the registry's" \
      "$([ "$rc" = 0 ] && if [ "$2" = stay ]; then [ -e "$f/invoked.timestamp" ] && [ -e "$g/invoked.timestamp" ]; else [ ! -e "$f" ] && [ ! -e "$g" ]; fi; echo $?)" "$out
$(ls -d "$f" "$g" 2>&1)"
  }
  # (The toys have no crate. The stand-in for cargo names `a` as the workspace's
  # one, so the build of `cc` beside it is one of the registry's; gate-test.sh and
  # gate-builds-test.sh have real ones.)
  build() { mkdir -p "$f" "$g" && : >"$f/invoked.timestamp" && : >"$g/invoked.timestamp"; }
  # (The mark says what the caller had set for the crates in C: here nothing, and
  # this is the digest of nothing.)
  mark() { echo e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855 >"$LF_GATE_DIR/target/.gate-built"; }
  for v in ".fingerprint/a-1 .fingerprint/cc-1" "build/a/1/fingerprint build/cc/1/fingerprint"; do # older and newer cargo
    f="$LF_GATE_DIR/target/debug/${v% *}" g="$LF_GATE_DIR/target/debug/${v#* }"
    build
    rm -f "$LF_GATE_DIR/target/.gate-built"
    cached "a build cache without the gate's mark (${v% *})" go
    build && sleep 0.1 && mark
    cached "a build that is older than the mark" stay
    build
    cached "a build that is younger than the mark" go
    build && sleep 0.1 && mark
    touch -t 203801010000 "$LF_GATE_DIR/target/.gate-built"
    cached "a mark that is younger than now" go
    build && sleep 0.1 && : >"$LF_GATE_DIR/target/.gate-built"
    cached "a mark that does not say what the caller had set for the crates in C" go
    build && sleep 0.1 && mark
    START=(env CFLAGS=-g0)
    cached "a mark of a run for which the caller had set something else" go
    build && sleep 0.1 && touch "$LF_GATE_DIR/target/.gate-built"
    cached "a mark of a run for which the caller had set the same" stay
    START=(env)
  done
  for v in "" "{"; do
    build && sleep 0.1 && mark
    if [ -n "$v" ]; then echo "$v" >"$LF_GATE_DIR/times.json"; else rm "$LF_GATE_DIR/times.json"; fi
    cached "a record of the files' times that is $([ -n "$v" ] && echo cut short || echo not there)" go
  done
  # The times are the gate's own: by content, whatever the checkout says.
  gate pass
  touch -t 202001010000 "$LF_GATE_DIR/wt/eval/test_a.py" "$LF_GATE_DIR/wt/eval"
  gate pass
  truth "a file whose time is not the gate's gets that one back" \
    "$([ "$rc" = 0 ] && [ -z "$(find "$LF_GATE_DIR/wt/eval" ! -newermt 2020-01-02)" ]; echo $?)" "$(ls -la "$LF_GATE_DIR/wt/eval") $out"
  # The settings that shut out others keep their time, or clippy would do all anew.
  touch -t 202001010000 "$LF_GATE_DIR/.clippy.toml" "$LF_GATE_DIR/.rustfmt.toml"
  gate pass
  truth "the empty settings of clippy and rustfmt are not written anew" \
    "$([ "$rc" = 0 ] && [ -z "$(find "$LF_GATE_DIR/.clippy.toml" "$LF_GATE_DIR/.rustfmt.toml" -newermt 2020-01-02)" ]; echo $?)" "$out"
  echo x >"$LF_GATE_DIR/.clippy.toml" && rm "$LF_GATE_DIR/.rustfmt.toml" && ln -s nowhere "$LF_GATE_DIR/.rustfmt.toml" && : >"$LF_GATE_DIR/clippy.toml"
  gate pass
  truth "... but what is not empty, or a link, or comes before them, goes" \
    "$([ "$rc" = 0 ] && [ ! -s "$LF_GATE_DIR/.clippy.toml" ] && [ -f "$LF_GATE_DIR/.rustfmt.toml" ] && [ ! -L "$LF_GATE_DIR/.rustfmt.toml" ] &&
      [ ! -e "$LF_GATE_DIR/clippy.toml" ]; echo $?)" "$(ls -la "$LF_GATE_DIR") $out"
  # Each alone, or the other of the same tool would have it written anew.
  local other
  for v in .clippy.toml clippy.toml .rustfmt.toml rustfmt.toml; do
    other="$(sed 's/clippy/RUSTFMT/; s/rustfmt/clippy/; s/RUSTFMT/rustfmt/' <<<"$v")"
    echo x >"$LF_GATE_DIR/$v"
    ln -sfn nowhere "$LF_GATE_DIR/$other"
    gate pass
    truth "... also $v alone, with content, and $other alone, a link" \
      "$([ "$rc" = 0 ] && [ ! -s "$LF_GATE_DIR/$v" ] && [ ! -L "$LF_GATE_DIR/$other" ]; echo $?)" "$(ls -la "$LF_GATE_DIR") $out"
  done
  mkdir -p "$LF_GATE_DIR/target/debug/other" && mark
  gate pass
  truth "a build cache in which no build is known goes" "$([ "$rc" = 0 ] && [ ! -e "$LF_GATE_DIR/target/debug" ]; echo $?)" "$out"
  build && sleep 0.1 && mark
  gate tree_edit
  truth "a run whose tree was changed leaves no mark" "$([ "$rc" = 1 ] && [ ! -e "$LF_GATE_DIR/target/.gate-built" ]; echo $?)" "$out"

  # ---- what the caller sets
  # Every variable that the repository's programs and tests read, and every name
  # that looks like one by which a test rewrites what it expects: none reaches a
  # step but those listed here. A new one is given a prefix that the gate knows,
  # or is added to passes_on in gate.sh.
  keep="HOME PATH XDG_CONFIG_HOME LANTERNFISH_DATA LANTERNFISH_MIN_FREE_GB LANTERNFISH_GIT LANTERNFISH_RG LANTERNFISH_GREP
    LANTERNFISH_ZOEKT_BIN LANTERNFISH_ZOEKT_RE2_BIN LANTERNFISH_REQUIRE_ZOEKT LANTERNFISH_REQUIRE_ZOEKT_RE2"
  # (Apart from the command that runs it, for bash 3.2, as in part_config.)
  cat >"$TMP/names.py" <<'PY'
import pathlib, re, subprocess, sys
root = pathlib.Path(sys.argv[1])
files = subprocess.run(["git", "-C", str(root), "ls-files", "-z"], check=True, stdout=subprocess.PIPE).stdout.decode()
found, consts, used = set(), {}, set()
for f in filter(None, files.split("\0")):
    if f.startswith("scripts/gate"):  # the gate's own words
        continue
    try:
        text = (root / f).read_text()
    except (OSError, UnicodeDecodeError):
        continue
    found.update(re.findall(r"\b[A-Z][A-Z0-9_]*_(?:(?:RE)?BLESS|REGEN(?:ERATE)?|OVERWRITE)\b", text))
    found.update(re.findall(r"(?<=`)[A-Z][A-Z0-9]*_[A-Z0-9_]*(?=(?:=1|=<path>)[ `])", text) if f.endswith(".rs") else ())
    if f.endswith(".rs"):
        found.update(re.findall(r"""\b(?:env::var|env::var_os|option_env!|env!)\(\s*"([A-Z][A-Z0-9_]*)\"""", text))
        # Through a function of the file's own, which may put a prefix before it.
        found.update(re.findall(r"""\bvar\(\s*"([A-Z][A-Z0-9]*_[A-Z0-9_]*)\"""", text))
        here = dict(re.findall(r"""\bconst (\w+): &(?:'static )?str\s*=\s*"([A-Z][A-Z0-9_]*)\"""", text))
        for c in re.findall(r"\benv::(?:var|var_os)\(\s*&?(?:\w+::)*([A-Z][A-Z0-9_]*)", text):
            if c in here:
                found.add(here[c])
            else:
                used.add(c)
        for c, name in here.items():
            consts.setdefault(c, set()).add(name)
    elif f.endswith(".py") and not f.startswith("scripts/test_"):
        found.update(re.findall(r"""environ(?:\.get\(|\[)\s*["']([A-Z][A-Z0-9_]*)""", text))
for c in used:
    found |= consts.get(c, set())
print(" ".join(sorted(n for n in found if not n.startswith("CARGO_"))))
PY
  names="$(python3 -I "$TMP/names.py" "$(dirname "$GATE")/..")"
  for v in LANTERNFISH_BLESS LANTERNFISH_NAV_BLESS LANTERNFISH_STORE_VALUES_BLESS SB_GLOBS_WRITE R142A_SEEDS LANTERNFISH_FUZZ_CASES; do
    truth "(the search finds $v)" "$(tr " " "\n" <<<"$names" | grep -x "$v" >/dev/null; echo $?)" "$names"
  done
  START=(env)
  for v in $names BLESS OTHER_BLESS LANTERNFISH_NEW_ONE CLIPPY_CONF_DIR CLIPPY_ARGS PYTHONOPTIMIZE PYTHONPATH GIT_EXEC_PATH \
    CARGO_TERM_QUIET CARGO_TERM_PROGRESS_WHEN FORCE_COLOR CLICOLOR_FORCE GIT_LITERAL_PATHSPECS GIT_ATTR_SOURCE GIT_EXTERNAL_DIFF NEXTEST_TEST_THREADS RUSTC_WORKSPACE_WRAPPER CDPATH ENV GREP_OPTIONS \
    LD_AUDIT; do
    # shellcheck disable=SC2086,SC2116
    case " $(echo $keep) " in *" $v "*) ;; *) START+=("$v=/nowhere") ;; esac
  done
  # A library that is there: macOS starts no program with one that is missing.
  START+=("DYLD_INSERT_LIBRARIES=/usr/lib/libSystem.B.dylib")
  gate pass
  START=(env)
  truth "no variable that the tests read, and none that rewrites what they expect, reaches a step" \
    "$([ "$rc" = 0 ] && [ -s "$REC/step.env" ] && ! grep -e '=/nowhere$' -e '^DYLD_INSERT_LIBRARIES=' "$REC/step.env" >/dev/null; echo $?)" "$out
$(grep -e '=/nowhere$' -e '^DYLD_INSERT_LIBRARIES=' "$REC/step.env")"
  truth "... and the gate says which it was given" "$(grep -q "^gate: the caller's variables that do not reach the checks: .*LANTERNFISH_BLESS" <<<"$out"; echo $?)" "$out"
  # A name with a dot is none to the shell, which cannot unset it and passes it
  # on all the same; bash 3.2 lists it among its own, bash 5 does not.
  START=(env CARGO_X.y=/nowhere LANTERNFISH_BLESS.x=/nowhere LANTERNFISH_BLESS=/nowhere)
  gate pass
  START=(env)
  truth "a name with a dot that the tools or the tests could go by reaches no step either" \
    "$([ "$rc" = 0 ] && [ -s "$REC/step.env" ] && ! grep '=/nowhere$' "$REC/step.env" >/dev/null; echo $?)" "$out
$(grep '=/nowhere$' "$REC/step.env")"
  truth "... the shell is not asked to unset it" "$(! grep -q 'not a valid identifier' <<<"$out"; echo $?)" "$out"
  truth "... and the gate names it as what it is, apart from those that the shell unsets" \
    "$(grep -qx "gate: the caller's variables that are no names to the shell, and that nothing the gate starts is given: CARGO_X.y LANTERNFISH_BLESS.x" <<<"$out" &&
      grep -qx "gate: the caller's variables that do not reach the checks: LANTERNFISH_BLESS" <<<"$out"; echo $?)" "$out"
  # So is a name with any other character, or with a digit first: bash 3.2 lists
  # these too, and no shell unsets them. Under /bin/bash where that is 3.2.
  if /bin/bash -c '[ "${BASH_VERSINFO[0]}" = 3 ]' 2>/dev/null; then GATE_BASH=/bin/bash; fi
  START=(env LANTERNFISH_BLESS+x=/nowhere "LANTERNFISH_BLESS x=/nowhere" 9_BLESS=/nowhere "OTHER+x=/elsewhere" LANTERNFISH_BLESS=/nowhere)
  gate pass
  START=(env)
  truth "a name with a plus sign, a space or a digit first that the tests could go by reaches no step (bash $("$GATE_BASH" -c 'echo "${BASH_VERSINFO[0]}.${BASH_VERSINFO[1]}"'))" \
    "$([ "$rc" = 0 ] && [ -s "$REC/step.env" ] && ! grep '=/nowhere$' "$REC/step.env" >/dev/null; echo $?)" "$out
$(grep '=/nowhere$' "$REC/step.env")"
  truth "... the shell is not asked to unset it" "$(! grep -q 'not a valid identifier' <<<"$out"; echo $?)" "$out"
  truth "... and the gate names each, apart from those that the shell unsets" \
    "$(grep -qxF "gate: the caller's variables that are no names to the shell, and that nothing the gate starts is given: 9_BLESS LANTERNFISH_BLESS\\ x LANTERNFISH_BLESS+x" <<<"$out" &&
      grep -qx "gate: the caller's variables that do not reach the checks: LANTERNFISH_BLESS" <<<"$out"; echo $?)" "$out"
  truth "... one that nothing goes by reaches the steps, as any other name does" "$(grep -qx 'OTHER+x=/elsewhere' "$REC/step.env"; echo $?)" "$(cat "$REC/step.env")"
  # The gate cannot ask which names are none to the shell: it does not go on as if
  # there were none.
  for v in nonames_first nonames_cut; do
    START=(env LANTERNFISH_BLESS+x=/nowhere)
    gate "$v"
    START=(env)
    truth "a gate that cannot read which names are none to the shell ($v) ends with 2 and says so" \
      "$([ "$rc" = 2 ] && grep -qx "gate: the names of the caller's variables could not be read: nothing runs" <<<"$out"; echo $?)" "exit $rc, $out"
    truth "... and runs no step" "$([ ! -e "$REC/ran" ] && [ ! -e "$REC/step.env" ] && ! grep -q -e '^GATE' -e '^  ok ' <<<"$out"; echo $?)" "$out
$(ls "$REC")"
  done
  GATE_BASH=bash
  START=(env GIT_CONFIG_GLOBAL="$TMP/none" GIT_SSL_CAINFO=x CARGO_HOME="$HOME/.cargo" CARGO_NET_RETRY=3 LANTERNFISH_DATA=/data)
  gate pass
  truth "what the machine sets reaches a step" "$([ "$rc" = 0 ] && [ "$(grep -c -x -e "GIT_CONFIG_GLOBAL=$TMP/none" -e GIT_SSL_CAINFO=x \
    -e "CARGO_HOME=$HOME/.cargo" -e CARGO_NET_RETRY=3 -e LANTERNFISH_DATA=/data "$REC/step.env")" = 5 ]; echo $?)" "$out"
  truth "... the gate's build directory reaches cargo, and no script test" \
    "$(grep -qx "CARGO_BUILD_BUILD_DIR=$LF_GATE_DIR/target" "$REC/step.env" && grep -qx 'build dir: ' "$REC/build-dir"; echo $?)" "$(cat "$REC/build-dir")"
  truth "... and no program stands before rustc" "$(grep -qx RUSTC_WRAPPER= "$REC/step.env" && grep -qx RUSTC_WORKSPACE_WRAPPER= "$REC/step.env"; echo $?)"
  START=(env LANTERNFISH_RG=/x/rg LANTERNFISH_REQUIRE_ZOEKT=1)
  gate pass
  START=(env)
  truth "a program that the caller chooses for the tests is named in the verdict" \
    "$([ "$rc" = 0 ] && grep -q '^GATE PASS [0-9a-f]* \[full: --full was given; the caller sets LANTERNFISH_RG LANTERNFISH_REQUIRE_ZOEKT\] (' <<<"$out"; echo $?)" "$out"
  START=(env CFLAGS=-g0)
  gate pass
  START=(env)
  truth "... and so are flags for the C compiler" "$([ "$rc" = 0 ] && grep -q '^GATE PASS .*; the caller sets CFLAGS\]' <<<"$out"; echo $?)" "$out"
  # A run with such a flag that is killed while it builds leaves its builds and no
  # mark. The next run, without the flag, names none: so it keeps none of them.
  gate pass
  build && sleep 0.1 && mark
  START=(env CFLAGS=-g0)
  start_stop
  START=(env)
  truth "(the run with the flag has cleared the build cache)" "$([ ! -e "$f" ] && [ ! -e "$g" ]; echo $?)" "$(cat "$TMP/out")"
  build # as its cargo would
  kill -KILL -- "-$GATE_PID"
  wait_gate 30
  gone "(the run with the flag is killed)" 2
  rm -rf "$LF_GATE_DIR/lock"
  gate pass
  truth "after a run with a flag for the C compiler that was killed while it built, a run without it keeps no build, the registry's neither" \
    "$([ "$rc" = 0 ] && grep '^GATE PASS ' <<<"$out" | grep -v 'the caller sets' >/dev/null && [ ! -e "$f" ] && [ ! -e "$g" ]; echo $?)" "$out
$(ls -d "$f" "$g" 2>&1)"
  # Whatever else the build of the crates in C goes by: with a target or a host in
  # the name, in a form that is no name to the shell, and with nothing in it.
  local host
  host="$(rustc -vV | sed -n 's/^host: //p')"
  chosen() { # the names, sorted
    local a=()
    for v in $1; do a+=("$v=${VALUE--DX=1}"); done
    START=(env "${a[@]}")
    gate pass
    START=(env)
    truth "what the caller sets for the crates in C is named in the verdict: $1" \
      "$([ "$rc" = 0 ] && grep -q "^GATE PASS .*; the caller sets $1\]" <<<"$out" && [ ! -e "$LF_GATE_DIR/proof/$head" ]; echo $?)" "$out"
  }
  chosen "CC_${host//-/_} CFLAGS_${host//-/_} HOST_CC LIBSQLITE3_FLAGS SQLITE_MAX_COLUMN TARGET_CFLAGS"
  # (bash 3.2 passes no such name on, and then the build does not see it either.)
  # (No -q: grep would end at the first match, and env die of the closed pipe.)
  if env "CFLAGS_$host=1" bash -c env | grep "^CFLAGS_$host=" >/dev/null; then chosen "CFLAGS_$host"; else
    START=(env "CFLAGS_$host=1")
    gate pass
    START=(env)
    truth "a name that this shell passes on to nobody does not reach a step" "$([ "$rc" = 0 ] && ! grep -q "^CFLAGS_$host=" "$REC/step.env"; echo $?)" "$out"
  fi
  VALUE="" chosen "CFLAGS_${host//-/_} CRATE_CC_NO_DEFAULTS"
  # (As above: bash 3.2 passes no name with a dot on.)
  if env "CC_a.b=1" bash -c env | grep "^CC_a.b=" >/dev/null; then chosen "CC_a.b"; else
    START=(env "CC_a.b=1")
    gate pass
    START=(env)
    truth "a name with a dot that this shell passes on to nobody does not reach a step" "$([ "$rc" = 0 ] && ! grep -q "^CC_a.b=" "$REC/step.env"; echo $?)" "$out"
  fi
  # What changes no build is not named, and a value of several lines sets nothing
  # that one of its lines looks like.
  START=(env GCC_COLORS=error=01)
  gate pass
  START=(env)
  truth "GCC_COLORS, which only colours what the compiler says, is not named and reaches no step" \
    "$([ "$rc" = 0 ] && grep '^GATE PASS ' <<<"$out" | grep -v 'the caller sets' >/dev/null && ! grep -q '^GCC_COLORS=' "$REC/step.env"; echo $?)" "$out"
  START=(env "EDITOR=$(printf 'x\nCC=clang\nLANTERNFISH_BLESS=1')")
  gate pass
  START=(env)
  truth "a line of a value that looks like a setting is none: the verdict names no CC, and nothing is said to be kept from the checks" \
    "$([ "$rc" = 0 ] && grep -q '^GATE PASS ' <<<"$out" && ! grep -q -e 'the caller sets' -e 'do not reach the checks' <<<"$out"; echo $?)" "$out"
  START=(env CC=cc)
  gate nonames
  START=(env)
  truth "a gate that cannot read the names of the environment: GATE FAIL says so, and nothing runs" \
    "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: what the caller sets for the crates in C could not be read' <<<"$out" && ! grep -q '^GATE PASS' <<<"$out" && [ ! -e "$REC/ran" ]; echo $?)" "exit $rc, $out"
  START=(env "EDITOR=$(printf 'x\nCFLAGS=-g0')" CC=cc)
  gate pass
  START=(env)
  truth "... and beside such a value a CC that is set is named, alone" "$([ "$rc" = 0 ] && grep -q '^GATE PASS .*; the caller sets CC\] (' <<<"$out"; echo $?)" "$out"
  # And each that the build scripts of the locked crates read, by their sources.
  # (Asked of the gate's own list: some of them stop Apple's git and python3.)
  cat >"$TMP/reads.py" <<'PY'
import json, os, re, subprocess, sys
from pathlib import Path
host = sys.argv[1]
meta = json.loads(subprocess.run(["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", host],
                                 check=True, stdout=subprocess.PIPE).stdout)
used = {n["id"] for n in meta["resolve"]["nodes"]}
HELP = {"cc", "pkg-config", "vcpkg", "cmake", "autocfg", "bindgen", "clang-sys"}
# What cargo sets for a build script, or the gate keeps from it, or changes nothing.
OWN = re.compile(r"(CARGO|RUST)\w*|OUT_DIR|TARGET|HOST|PROFILE|DEBUG|OPT_LEVEL|NUM_JOBS|PATH|LC_ALL|LOCALAPPDATA|CC_TEST_\w*")
READ = re.compile(r"""(?:\b(?:\w*env\w*|var|var_os|defined|get_command|get_base_archiver_variant)!?\(\s*&?(?:format!\()?|rerun-if-env-changed=)"?([^"\s\\)]+)""")
names, scripts = set(), 0
for p in meta["packages"]:
    if p["id"] not in used or p["source"] is None:
        continue
    builds = [t["src_path"] for t in p["targets"] if "custom-build" in t["kind"]]
    files = [Path(b) for b in builds]
    scripts += len(files)
    if p["name"] in HELP:
        files += Path(p["manifest_path"]).parent.glob("src/**/*.rs")
    for f in files:
        text = re.sub(r"(?m)^\s*//.*$", "", f.read_text(errors="replace"))
        text = text.split("#[cfg(test)]\nmod ")[0]
        found = READ.findall(text) + re.findall(r'(?m)^\s*(?:pub )?(?:const|static) \w+: &(?:\'static )?str = "([A-Z0-9_]+)";', text)
        # The lists of names that cc gives to cargo for the compiler.
        found += re.findall(r'"([A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+|CPATH|INCLUDE|LIBPATH|SDKROOT|TOOLCHAINS)"[],]', text) if p["name"] == "cc" else []
        # And the names that it chooses between, for C and for C++.
        found += re.findall(r'(?m)^\s*\("([A-Z]+)", "|\{ "([A-Z]+)" \}', text) if p["name"] == "cc" else []
        for n in found:
            n = "".join(n)  # of two groups one is empty
            n = re.sub(r"\{[^}]*\}", "X", n)  # a part that is filled in
            if re.fullmatch(r"[A-Z][A-Z0-9_]*[A-Z0-9]", n) and not re.fullmatch("X(_X)*", n) and not OWN.fullmatch(n):
                names.add(n)
assert scripts > 10, scripts
print(" ".join(sorted(names)))
PY
  v="$(cd "$(dirname "$GATE")/.." && python3 -I "$TMP/reads.py" "$host")"
  truth "(the build scripts of the locked crates read LIBSQLITE3_FLAGS, CC_FORCE_DISABLE, PKG_CONFIG_ALL_STATIC, SDKROOT, AR, RANLIB, CC, CXX, CXXFLAGS and EXTERNAL_INCLUDE)" \
    "$([ "$(tr ' ' '\n' <<<"$v" | grep -cx -e LIBSQLITE3_FLAGS -e CC_FORCE_DISABLE -e PKG_CONFIG_ALL_STATIC -e SDKROOT \
      -e AR -e RANLIB -e CC -e CXX -e CXXFLAGS -e EXTERNAL_INCLUDE)" = 10 ]; echo $?)" "$v"
  local unknown="" n
  for n in $v; do builds_with "$n" 2>/dev/null || unknown="$unknown $n"; done
  truth "... and the gate knows each that they read" "$([ -z "$unknown" ]; echo $?)" "not in builds_with:$unknown"
  for n in HOME USER LANG LD_LIBRARY_PATH TMPDIR ACCEPT; do
    truth "... but $n is none of them" "$(! builds_with "$n"; echo $?)"
  done
  # Such a pass is of the commit with those tools, and serves no later run.
  serves() { # does the last run's pass count as the day's, and as the ground of a re-check?
    [ "$rc" = 0 ] && [ -e "$LF_GATE_DIR/last-full" ] && [ -e "$LF_GATE_DIR/proof/$head" ]
  }
  serves_not() { [ "$rc" = 0 ] && [ ! -e "$LF_GATE_DIR/last-full" ] && [ ! -e "$LF_GATE_DIR/proof/$head" ]; }
  gate pass
  truth "(a pass with nothing of the caller's is the day's full pass and the proof of a docs re-check)" "$(serves; echo $?)" "$out"
  rm "$LF_GATE_DIR/last-full"
  for v in LANTERNFISH_GIT=/x/git CC=cc; do
    START=(env "$v")
    gate pass
    START=(env)
    truth "... one with $v is neither" "$(serves_not; echo $?)" "$out"
  done
  mkdir "$TMP/.cargo" && printf '[profile.dev]\nopt-level = 1\n' >"$TMP/.cargo/config.toml"
  gate pass
  : >"$TMP/.cargo/config.toml"
  truth "... nor is one with settings of cargo from outside the commit" \
    "$(serves_not && grep -q '^GATE PASS .*sets profile.dev.opt-level\]' <<<"$out"; echo $?)" "$out"

  # Functions of the caller's, in place of programs: the gate itself, and not
  # with the toys' stand-ins, which would be such functions too. No crate is
  # there to build, so clippy and the tests fail; cargo as a function would pass.
  # (The last: a commit found by words that hold an option is no option.)
  git commit -q --allow-empty -m "x --plan y"
  for v in exported BASH_ENV named; do
    (
      ref=HEAD
      [ "$v" != named ] || ref="HEAD^{/x --plan y}"
      cargo() { case "$1 $2" in "nextest --version") echo 'cargo-nextest 0.9.152' ;; "nextest run") echo '     Summary [   0.310s] 8 tests run: 8 passed' ;; esac; }
      if [ "$v" != BASH_ENV ]; then export -f cargo; else declare -f cargo >"$TMP/env.sh" && export BASH_ENV="$TMP/env.sh"; fi
      MODE=pass bash "$GATE" --full "$ref" >"$TMP/out" 2>&1
    )
    rc=$?
    out="$(cat "$TMP/out")"
    truth "a function cargo of the caller's ($v) does not stand in for cargo" \
      "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*:.* clippy' <<<"$out"; echo $?)" "$out"
  done

  git reset -q --hard "$head"

  # ---- the path check does not go by the user's attributes
  git checkout -q -b paths main
  cp "$(dirname "$GATE")/check-no-local-paths.sh" scripts/
  printf '/%s/someone/x\n' Users >p.txt
  git add . && git commit -q -m "a path"
  echo '*.txt binary' >"$TMP/attributes"
  git config -f "$TMP/gitconfig" core.attributesFile "$TMP/attributes"
  START=(env GIT_CONFIG_GLOBAL="$TMP/gitconfig")
  gate pass
  START=(env)
  truth "a local path in a file that the user's git takes for binary: GATE FAIL" \
    "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: paths \[' <<<"$out"; echo $?)" "$out"
  mkdir -p .git/info && cp "$TMP/attributes" .git/info/attributes
  gate pass
  truth "... and in one that the repository's info/attributes names: refused" \
    "$([ "$rc" = 1 ] && grep -q '^  refused: .*info/attributes has attributes of its own' <<<"$out"; echo $?)" "$out"
  rm .git/info/attributes
  git checkout -q main

  # ---- a gate that is not the commit's own
  git checkout -q -b gates main
  cp "$GATE" scripts/gate.sh
  git add . && git commit -q -m "the gate"
  git branch -q -f main && rm -f "$LF_GATE_DIR/last-full"
  gate pass
  truth "a commit with this gate: nothing is said of it" "$([ "$rc" = 0 ] && ! grep -q "not the commit's" <<<"$out"; echo $?)" "$out"
  truth "... and its pass is on record, with the gate" "$([ -e "$LF_GATE_DIR/last-full" ] &&
    grep -qx "gate=$(git rev-parse HEAD:scripts/gate.sh)" "$LF_GATE_DIR/proof/$(git rev-parse HEAD)"; echo $?)"
  echo '# more' >>scripts/gate.sh
  git add . && git commit -q -m "another gate"
  rm -f "$LF_GATE_DIR/last-full"
  gate pass
  truth "a commit with another gate: the verdict says so" "$([ "$rc" = 0 ] && grep -q "^GATE PASS .*; scripts/gate.sh is not the commit's, so this pass is no proof for a later run\]" <<<"$out"; echo $?)" "$out"
  truth "... and it is neither the day's full pass nor the proof of a docs re-check" \
    "$([ ! -e "$LF_GATE_DIR/last-full" ] && [ ! -e "$LF_GATE_DIR/proof/$(git rev-parse HEAD)" ]; echo $?)" "$(ls "$LF_GATE_DIR/proof")"
  git checkout -q main
}

part_config() {
  # ---- what can leave tests out. The gate's check alone, in a workspace of
  # two crates; no build runs. gate-test.sh has a real run with it.
  sed -n '/^check_config() {$/,/^}$/p' "$GATE" >"$TMP/check"
  truth "the check is where this test expects it" "$(grep -q '^PYCONFIG$' "$TMP/check"; echo $?)"
  source "$TMP/check"
  # With the PATH that the gate gives it: the caller's may have cargo and no cargo-fmt.
  sed -n '/^for d in .*\.cargo\/bin/,/^export PATH$/p' "$GATE" >"$TMP/path"
  truth "... and so is the gate's PATH" "$(grep -q '^export PATH$' "$TMP/path"; echo $?)"
  source "$TMP/path"
  # And with what the gate sets for cargo's output.
  eval "$(sed -n '/^export CARGO_TERM_/p' "$GATE")"
  unset CARGO_BUILD_TARGET RUSTFLAGS
  local root made="$TMP/made" v
  root="$(cd "$(dirname "$GATE")/.." && pwd)"
  git init -q "$made" && cd "$made" || exit 1
  mkdir -p crates/a/src crates/a/tests crates/b/src/bin
  printf '[workspace]\nresolver = "2"\nmembers = ["crates/a", "crates/b"]\n' >Cargo.toml
  cp "$root/rust-toolchain.toml" .
  for v in a b; do
    printf '[package]\nname = "%s"\nversion = "0.0.0"\nedition = "2021"\n' "$v" >"crates/$v/Cargo.toml"
    echo '#[test] fn t() {}' >"crates/$v/src/lib.rs"
  done
  echo 'fn main() {}' >crates/b/src/bin/tool.rs
  echo '#[test] fn u() {}' >crates/a/tests/u.rs
  mkdir crates/a/tests/common && echo '' >crates/a/tests/common/mod.rs
  git add . && git commit -q -m base
  # NAME, "passes" or "refused", a pattern of what is said ("" for nothing):
  # what is there now is checked, and undone.
  config() {
    git add .
    out="$(check_config 2>&1)" && rc=0 || rc=$?
    truth "$1: $2${3:+, and said}" "$([ "$rc" = "$([ "$2" = passes ] && echo 0 || echo 1)" ] &&
      if [ -n "$3" ]; then grep -q -- "$3" <<<"$out"; else ! grep -E '^  (refused|not run|may change|note)' <<<"$out"; fi >/dev/null; echo $?)" "exit $rc, $out"
    git reset -q --hard && git clean -qfdx
  }
  # And with the tools of the toolchain itself, as the gate has them.
  sed -n '/^own_tools() {$/,/^}$/p' "$GATE" >"$TMP/own"
  truth "... and so is its choice of the tools" "$(grep -q '^own_tools() {$' "$TMP/own"; echo $?)"
  source "$TMP/own"
  local before="$PATH"
  own_tools
  config "nothing out of the way" passes ""
  truth "... and it names the toolchain" "$(grep -q '^  toolchain: rustc [0-9]' <<<"$out"; echo $?)" "$out"

  # nextest's configuration: the first line is the table, the rest goes below
  next() { # NAME of the setting, the file's text
    mkdir -p .config && printf '%b\n' "$2" >.config/nextest.toml
    config "nextest: $1" refused "refused: .config/nextest.toml sets $1:"
  }
  next profile.default.default-filter '[profile.default]\ndefault-filter = "package(=a)"'
  next profile.default.overrides.default-filter "[[profile.default.overrides]]\nplatform = 'cfg(unix)'\ndefault-filter = 'package(=a)'"
  next profile.default.retries '[profile.default]\nretries = 2'
  next profile.default.overrides.retries.count "[[profile.default.overrides]]\nfilter = 'all()'\nretries = { backoff = 'fixed', count = 2 }"
  next profile.default.flaky-result '[profile.default]\nflaky-result = "pass"'
  next profile.default.slow-timeout.on-timeout '[profile.default]\nslow-timeout = { period = "1s", terminate-after = 1, "on\\u002dtimeout" = "pass" }'
  next profile.default.run-extra-args '[profile.default]\nrun-extra-args = ["--skip", "t"]'
  next profile.default.scripts.run-wrapper "[[profile.default.scripts]]\nfilter = 'all()'\nrun-wrapper = 'x'"
  next scripts.wrapper.x.command '[scripts.wrapper.x]\ncommand = "true"'
  next experimental 'experimental = ["setup-scripts"]'
  next profile.default.inherits '[profile.default]\ninherits = "ci"'
  mkdir .cargo && echo 'experimental = ["wrapper-scripts"]' | tee .cargo/config.toml >"$TMP/toml"
  mkdir .config && cp "$TMP/toml" .config/nextest.toml
  config "nextest: a setting that cargo's configuration has too" refused "refused: .config/nextest.toml sets experimental:"
  mkdir .config && echo '[profile.default' >.config/nextest.toml
  config "nextest: a file that cannot be read" refused "is not known (see the log)"
  mkdir .config && ln -s nowhere .config/nextest.toml
  config "nextest: a link to nothing" refused "is not known (see the log)"
  mkdir .config && cp "$root/.config/nextest.toml" .config/
  config "nextest: the file of this repository" passes ""

  # cargo's
  cargo_conf() { # NAME, what happens, a pattern, the file's text
    mkdir .cargo && printf '%b\n' "$4" >.cargo/config.toml
    config "cargo: $1" "$2" "$3"
  }
  cargo_conf "an alias for nextest" refused "refused: .* alias.nextest:" '[alias]\nnextest = "version"'
  cargo_conf "a runner" refused "refused: .* target.cfg(unix).runner:" "[target.'cfg(unix)']\nrunner = 'true'"
  cargo_conf "another target" refused "refused: .* build.target:" '[build]\ntarget = "x"'
  cargo_conf "flags for rustc" passes "note: .* build.rustflags$" '[build]\nrustflags = ["--cfg", "x"]'
  cargo_conf "a program for rustdoc" passes "note: .* build.rustdoc$" '[build]\nrustdoc = "true"'
  cargo_conf "the environment" passes "note: .* env.LANTERNFISH_X$" '[env]\nLANTERNFISH_X = "1"'
  cargo_conf "a build profile" passes "note: .* profile.test.debug-assertions$" '[profile.test]\ndebug-assertions = false'
  cargo_conf "what has no effect on a test" passes "" '[net]\nretry = 5\n[build]\njobs = 2\n[alias]\nb = "build"'

  # cargo's, outside the commit: in a directory above it
  above() { # NAME, what happens, a pattern, the file's text
    mkdir "$TMP/.cargo" && printf '%b\n' "$4" >"$TMP/.cargo/config.toml"
    config "cargo, above the commit: $1" "$2" "$3"
    rm -r "$TMP/.cargo"
  }
  local no="refused: cargo's configuration outside the commit sets" yes="for the verdict: cargo's configuration outside the commit sets"
  above "flags that silence the lints" refused "$no build.rustflags:" '[build]\nrustflags = ["--cap-lints", "allow"]'
  above "... beside a flag of the linker" refused "$no target.x.rustflags:" '[target.x]\nrustflags = "-C link-arg=-s --cap-lints allow"'
  above "flags of the linker" passes "$yes build.rustflags$" '[build]\nrustflags = ["-C", "link-arg=-fuse-ld=mold", "-Ctarget-cpu=native"]'
  above "a program for rustdoc" refused "$no build.rustdoc:" '[build]\nrustdoc = "true"'
  above "a program for rustc" refused "$no build.rustc:" '[build]\nrustc = "rustc"'
  above "the environment of the tests" refused "$no env.LANTERNFISH_BLESS:" '[env]\nLANTERNFISH_BLESS = "1"'
  above "... of the C compiler" passes "$yes env.CC$" '[env]\nCC = "cc"'
  above "no debug assertions" refused "$no profile.test.debug-assertions:" '[profile.test]\ndebug-assertions = false'
  above "an optimised build" passes "$yes profile.dev.opt-level$" '[profile.dev]\nopt-level = 1'
  above "another source of crates" passes "$yes source.x.directory$" '[source.x]\ndirectory = "/x"'
  above "settings for the output that the gate sets itself" passes "" '[term]\nquiet = true\nverbose = true\ncolor = "always"\nhyperlinks = true\nunicode = true\nprogress = { when = "always", width = 9, term-integration = true }'
  above "one that it does not know" refused "refused: .* term.new: the gate has no value of its own" '[term]\nnew = true'
  above "one that no variable overrules" refused "refused: .* term.progress: the gate has no value of its own" '[term]\nprogress = "always"'
  above "a crate in place of another" refused "$no paths:" 'paths = ["/x"]'
  above "a runner" refused "refused: .* target.x.runner:" '[target.x]\nrunner = "true"'
  mkdir "$TMP/.cargo" && printf '[net]\nretry = 5\n[build]\njobs = 2\ntarget-dir = "/x"\nrustc-wrapper = "x"\n[target.x]\nlinker = "x"\n' >"$TMP/.cargo/config.toml"
  out="$(check_config 2>&1)" && rc=0 || rc=$?
  truth "cargo, above the commit: jobs, a target directory, a linker, the network: passes, and none is for the verdict" \
    "$([ "$rc" = 0 ] && ! grep -q 'for the verdict' <<<"$out"; echo $?)" "$out"
  rm -r "$TMP/.cargo"

  # the tools
  mkdir "$TMP/tools"
  tool() { # NAME, the arguments it answers by itself, its answer
    printf '#!/bin/sh\n[ "$*" = "%s" ] && { echo "%s"; exit; }\nexec "%s" "$@"\n' "$2" "$3" "$(command -v "$1")" >"$TMP/tools/$1"
    chmod +x "$TMP/tools/$1"
    PATH="$TMP/tools:$PATH" config "$4" refused "$5"
    rm "$TMP/tools/$1"
  }
  tool rustc --version "rustc 1.0.0 (x)" "a toolchain that the commit does not name" "refused: the toolchain is not the "
  # Another program, though it says the right version, in each place where it can be.
  for v in cargo rustc rustdoc rustfmt cargo-fmt cargo-clippy clippy-driver; do
    tool "$v" "no such arguments" "" "a $v of the caller's before the toolchain's" "refused: \`$v\` is not that of the toolchain: it is $TMP/tools/$v, "
  done
  mkdir -p "$TMP/cargo-home/bin"
  printf '#!/bin/sh\nexec "%s" "$@"\n' "$(command -v cargo-clippy)" >"$TMP/cargo-home/bin/cargo-clippy" && chmod +x "$TMP/cargo-home/bin/cargo-clippy"
  CARGO_HOME="$TMP/cargo-home" config "one in cargo's home, where cargo looks before PATH" refused \
    "refused: \`cargo-clippy\` is not that of the toolchain: it is .*/cargo-home/bin/cargo-clippy, "
  out="$(PATH="$before" && CARGO_HOME="$TMP/cargo-home" && export CARGO_HOME && own_tools && check_config 2>&1)" && rc=0 || rc=$?
  truth "... but the gate puts the toolchain's before that one" "$rc" "$out"
  # A toolchain that rustup does not keep: another directory, or a link to one.
  RUSTUP_HOME="$TMP/no-rustup" config "a toolchain from elsewhere" refused "refused: the toolchain .* is not rustup's own 1[.0-9]* in .*/no-rustup/toolchains"
  mkdir -p "$TMP/linked/toolchains" && ln -s "$(rustc --print sysroot)" "$TMP/linked/toolchains/"
  RUSTUP_HOME="$TMP/linked" config "... or a link to one" refused "refused: the toolchain .* is not rustup's own"
  # The refusal says what to do when the toolchain is one of another rustup home,
  # as with a rustc on PATH that sets a RUSTUP_HOME of its own.
  v="$(dirname "$(dirname "$(cd "$(rustc --print sysroot)" && pwd -P)")")"
  RUSTUP_HOME="$TMP/no-rustup" config "... the refusal names the rustup home that keeps it, and the remedy" refused \
    "/no-rustup/toolchains: it is a toolchain of another rustup home, $v (.*); run the gate with RUSTUP_HOME=$v\$"
  # The gate names the toolchain by its real path: on macOS the temporary
  # directory is behind a link (/var is /private/var).
  v="$(cd "$TMP" && pwd -P)"
  tool rustc "--print sysroot" "$TMP/elsewhere/toolchain" "a toolchain that no rustup home keeps" "refused: the toolchain $v/elsewhere/toolchain is not rustup's own"
  truth "... and that refusal names no other home" "$(! grep -q 'RUSTUP_HOME=' <<<"$out"; echo $?)" "$out"

  # the manifests'
  printf '[lib]\ntest = false\ndoctest = false\n' >>crates/b/Cargo.toml
  config "a library with test = false" passes "^  not run: crates/b/src/lib.rs: test = false in b$"
  printf '[lib]\ndoctest = false\n' >>crates/b/Cargo.toml
  config "a library with doctest = false" passes "^  not run: the doctests of crates/b/src/lib.rs"
  printf '[[test]]\nname = "u"\nharness = false\n' >>crates/a/Cargo.toml
  config "a test program with harness = false" passes "^  may change which tests run or count: crates/a/Cargo.toml: harness = false$"
  printf 'description = "a harness"\n[dependencies]\nb-harness = { path = "../b", package = "b" }\n' >>crates/a/Cargo.toml
  config "a crate that is called a harness" passes ""
  printf '[[test]]\nname = "u"\nharness = false\n' | sed 's/harness/"h\\u0061rness"/' >>crates/a/Cargo.toml
  config "harness = false in other words" passes '^  may change which tests run or count: crates/a/Cargo.toml: "h'
  printf '[[test]]\nname = "u"\nrequired-features = ["f"]\n[features]\nf = []\n' >>crates/a/Cargo.toml
  config "a test program that needs a feature" passes "^  not run without the features f: crates/a/tests/u.rs$"
  sed 's/^edition/autotests = false\nedition/' crates/a/Cargo.toml >"$TMP/toml" && cp "$TMP/toml" crates/a/Cargo.toml
  config "autotests = false" passes "^  not run: crates/a/tests/u.rs is no program of its crate$"
  sed 's/^edition/autobins = false\nedition/' crates/b/Cargo.toml >"$TMP/toml" && cp "$TMP/toml" crates/b/Cargo.toml
  config "autobins = false" passes "^  not run: crates/b/src/bin/tool.rs is no program of its crate$"
  printf '[workspace]\nresolver = "2"\nmembers = ["crates/a"]\nexclude = ["crates/b"]\n' >Cargo.toml
  config "a crate that the workspace excludes" passes "^  not run: crates/b/Cargo.toml is no member of the workspace$"
  printf '[profile.test]\ndebug-assertions = false\n' >>Cargo.toml
  config "tests built without debug assertions" passes ": Cargo.toml: debug-assertions = false$"
  echo x >>Cargo.toml
  config "a manifest that cannot be read" refused "is not known (see the log)"
  printf '[package]\nname = "r"\nversion = "0.0.0"\nedition = "2021"\nworkspace = "crates"\n' >Cargo.toml
  printf '[workspace]\nmembers = ["..", "a", "b"]\n' >crates/Cargo.toml && mkdir src && : >src/lib.rs
  config "a workspace that is not the commit's" refused "refused: the workspace is that of "

  # what looks like a test and is not run
  for v in scripts/test_b.sh scripts/b_test.sh scripts/b_test.py scripts/test-b.py scripts/test.sh scripts/x-test.bash scripts/x-test.zsh ops/x/tests.b.sh \
    docs/b-test.sh crates/a/test_b.py b-test.sh; do
    mkdir -p "$(dirname "$v")" && echo 'exit 1' >"$v"
    config "$v" refused "refused: $v looks like a test and is not run"
  done
  mkdir -p ops/x scripts && echo 'exit 1' | tee ops/x/b-test.sh scripts/test-b.sh scripts/tests-of.txt scripts/macos-tests.sh >scripts/latest.sh
  config "test files that are run, and names that are no test's" passes ""
  mkdir -p scripts && printf 'import unittest\nclass T(unittest.TestCase):\n    def test_a(self): self.fail()\n' >scripts/test_b.py
  config "a test_*.py that does not run its tests" refused "refused: scripts/test_b.py has tests and does not run them"
  mkdir -p scripts && printf 'import unittest\nclass T(unittest.TestCase):\n    def test_a(self): self.fail()\nif __name__ == "__main__":\n    unittest.main()\n' >scripts/test_b.py
  config "... and one that does" passes ""

  # what lies outside the commit
  mkdir "$TMP/out-there" && printf '[package]\nname = "c"\nversion = "0.0.0"\nedition = "2021"\n' >"$TMP/out-there/Cargo.toml"
  mkdir "$TMP/out-there/src" && : >"$TMP/out-there/src/lib.rs"
  ln -s ../../../../out-there/src/lib.rs crates/a/src/far.rs
  config "a link that leaves the commit" refused "refused: crates/a/src/far.rs is a link to .*, outside the commit"
  # A directory beside it whose name begins as its own does.
  cp -R "$TMP/out-there" "$made-beside"
  ln -s ../../../../made-beside/src/lib.rs crates/a/src/far.rs
  config "a link to a directory of a like name beside it" refused "refused: crates/a/src/far.rs is a link to .*, outside the commit"
  printf '[dependencies]\nc = { path = "../../../made-beside" }\n' >>crates/a/Cargo.toml
  config "a crate from there" refused "refused: a takes c from .*, outside the commit"
  ln -s lib.rs crates/a/src/near.rs
  config "a link that stays in it" passes ""
  printf '[dependencies]\nc = { path = "../../../out-there" }\n' >>crates/a/Cargo.toml
  config "a crate from outside the commit" refused "refused: a takes c from .*, outside the commit"
  printf '[dependencies]\nc = "0.0.0"\n' >>crates/a/Cargo.toml
  printf '[patch.crates-io]\nc = { path = "../out-there" }\n' >>Cargo.toml
  cargo generate-lockfile --offline 2>"$TMP/out"
  truth "(a lock file with a crate in place of another)" "$?" "$(cat "$TMP/out")"
  config "a crate from outside in place of another" refused "refused: c is that of .*, outside the commit"
  # The older way. The one that is replaced has to be there, so it has a source here.
  mkdir -p "$TMP/vendor" "$TMP/.cargo" && cp -R "$TMP/out-there" "$TMP/vendor/c" && echo '{"files":{}}' >"$TMP/vendor/c/.cargo-checksum.json"
  printf '[source.crates-io]\nreplace-with = "here"\n[source.here]\ndirectory = "%s"\n' "$TMP/vendor" >"$TMP/.cargo/config.toml"
  printf '[dependencies]\nc = "0.0.0"\n' >>crates/a/Cargo.toml
  printf '[replace]\n"c:0.0.0" = { path = "../out-there" }\n' >>Cargo.toml
  cargo generate-lockfile --offline 2>"$TMP/out"
  truth "(a lock file with [replace])" "$?" "$(cat "$TMP/out")"
  config "... with [replace]" refused "refused: c is that of .*, outside the commit"
  : >"$TMP/.cargo/config.toml"

  export LANTERNFISH_FUZZ_CASES=1
  config "a setting of the caller's for the tests" passes "note: the caller sets, for the tests, .*LANTERNFISH_FUZZ_CASES"
  unset LANTERNFISH_FUZZ_CASES

  # ---- and in this repository
  cd "$root" || exit 1
  out="$(check_config 2>&1)" && rc=0 || rc=$?
  truth "nothing in this repository is refused" "$([ "$rc" = 0 ]; echo $?)" "$out"

  # ---- the guard of a step, with a table of processes and a clock made here:
  # what it takes for the step's, whom it signals, and when
  # (Apart from the command that runs it: bash 3.2 reads the quotes in it there.)
  cat >"$TMP/guard-test.py" <<'PY'
import sys, types
GATE, STEP, ME = 100, 200, 150
text = open(sys.argv[1]).read().split("\nGUARD='\n", 1)[1].split("\n'\n", 1)[0]
head, found, _ = text.partition("\nbegan = looked = ")
assert found
MARK = ":%d.1766600000.123:" % GATE  # as the gate makes them


class World:  # the guard's names, before its main loop
    def __init__(self, table, step_first=True):
        self.now, self.sent, self.tables = 0.0, [], None
        self.t = table
        sys.argv = ["-c", str(GATE), str(STEP), "0", "20", "/none", MARK]
        self.g = {}
        exec(head, self.g)
        real = self.g["os"]
        self.g["os"] = types.SimpleNamespace(
            getpid=lambda: ME, getppid=lambda: GATE, kill=self.kill, killpg=self.killpg,
            getpgid=lambda p: self.t[p][2], path=real.path)
        self.g["time"] = types.SimpleNamespace(monotonic=lambda: self.now, sleep=self.sleep)
        self.g["table"] = self.table
        self.deaf = set()

    def table(self):
        return dict(self.tables.pop(0) if self.tables else self.t)

    def sleep(self, s):
        self.now += s

    def kill(self, p, sig):
        self.sent.append((round(self.now, 1), p, int(sig)))
        if int(sig) == 9 or p not in self.deaf:
            self.t.pop(p, None)

    def killpg(self, g, sig):
        self.sent.append((round(self.now, 1), -g, int(sig)))
        for p in [p for p in self.t if self.t[p][2] == g and p not in self.deaf]:
            del self.t[p]


def row(start, parent, group, marked=False):
    return (start, parent, group, False, marked)


BASE = {1: row("0", 0, 1), GATE: row("1", 1, GATE), ME: row("3", GATE, ME)}
bad = 0


def check(name, got, want):
    global bad
    if got != want:
        bad += 1
        print("%s: %r, wanted %r" % (name, got, want))


def ids(procs):
    return sorted(procs)


good = MARK
for MARK in ("", ":", ":m:", ":100:", ":100..:", ":100.1766600000.1:", ":100.17.123:", ":101.1766600000.123:", good + "x", good[:-1], good + "\n"):
    try:
        World(BASE)
        got = "taken"
    except SystemExit as e:
        got = "refused" if e.code else "ended well"
    check("a mark that the gate does not make, %r" % MARK, got, "refused")
MARK = good

# The table itself, of this machine: it is only read.
import os
w = World(BASE)
real = {k: getattr(os, k) for k in dir(os)}
me, uid = os.getpid(), os.getuid()
for user, seen in (uid, True), (uid + 1, False):
    space = {}
    w.g["os"] = types.SimpleNamespace(**{**real, "getuid": lambda: user})
    exec(head[head.index("def table"):head.index("known = {}")], w.g, space)
    check("a process of the user %s own is in the table" % ("of its" if seen else "that is not its"), me in space["table"](), seen)

w = World({**BASE, STEP: row("2", GATE, STEP), 201: row("4", STEP, STEP), 202: row("4", 1, 202, True), 900: row("4", 1, 900)})
check("the step, its child and what has the mark", ids(w.g["look"](True)), [STEP, 201, 202])

w = World({**BASE, GATE: row("1", 1, STEP, True), STEP: row("2", GATE, STEP)})
check("the gate itself, though with the mark and in the group", ids(w.g["look"](True)), [STEP])

w = World({**BASE, STEP: row("9", 1, STEP), 201: row("9", STEP, STEP)})
check("the id of the step is another process's at the first look", ids(w.g["look"](True)), [])

w = World({**BASE, STEP: row("2", GATE, STEP), 300: row("4", STEP, 300)})
w.g["look"](True)
w.t[300] = row("5", 1, 300)
check("the id of one that has ended is another's", ids(w.g["look"]()), [STEP])
w.g["end"](20)
check("... which gets no signal", 300 in w.t, True)

w = World({**BASE, STEP: row("2", GATE, STEP), 400: row("4", STEP, 400), 401: row("4", 400, 400)})
w.g["look"](True)
del w.t[400]
check("a group outlives its leader", ids(w.g["look"]()), [STEP, 401])
del w.t[401]
w.t[400], w.t[402] = row("6", 1, 400), row("6", 400, 400)
check("the id of a group is another's", ids(w.g["look"]()), [STEP])

w = World({**BASE, STEP: row("2", GATE, STEP), 500: row("4", STEP, 500)})
w.g["look"](True)
del w.t[STEP]
full = dict(w.t)
full[501] = row("7", 1, 500)
w.tables = [dict(BASE), full]
check("one that hid from a look is found by the second", ids(w.g["left"]()), [500, 501])

w = World({**BASE, STEP: row("2", GATE, STEP), 201: row("4", STEP, STEP), 300: row("4", STEP, 300)})
w.g["look"](True)
w.g["end"](20)
check("the group first, then what is left", w.sent, [(0.0, -STEP, 15), (0.0, 300, 15)])

w = World({**BASE, STEP: row("2", GATE, STEP)})
w.deaf = {STEP}
w.g["look"](True)
w.g["end"](20)
first, last = w.sent[0], w.sent[-1]
check("a step deaf to TERM: one TERM", [s[1:] for s in w.sent], [(-STEP, 15), (STEP, 9)])
check("... and after its 20 s one second more, not ten", 20.9 <= last[0] <= 21.3, True)

w = World({**BASE, STEP: row("2", GATE, STEP), 300: row("4", STEP, 300)})
w.deaf = {300}
w.g["look"](True)
w.g["end"](20)
check("another that is deaf gets KILL after ten seconds", 9.9 <= w.sent[-1][0] <= 10.3, True)
sys.exit(1 if bad else 0)
PY
  out="$(python3 -I "$TMP/guard-test.py" "$GATE" 2>&1)" && rc=0 || rc=1
  truth "the guard takes only what is the step's own, and gives it its time" "$rc" "$out"
}

"part_$PART"
echo "gate-scripts-test.sh: $CHECKS checks of the part $PART, $FAILS failed"
[ "$FAILS" -eq 0 ] || exit 1
