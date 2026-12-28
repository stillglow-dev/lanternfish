#!/usr/bin/env bash
# Tests of scripts/gate.sh with real builds of small crates, in a throwaway
# repository: another build in the gate's build cache while the gate runs is
# noticed at any moment, whatever the caller's settings for cargo's output, a test that ends its program hides no other, and a
# second clone that shares the gate directory is measured against its own main.
# The parts have nothing in common and run side by side.
# INT, TERM, HUP and QUIT at their defaults, as in gate-test.sh.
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
PARTS="clippy build run blocked quiet verbose progress exits clones times tools flags"
PART="${2:-}"
case "${1:-}" in
  "") ;;
  --part) case " $PARTS " in *" $PART "*) ;; *) PART="" ;; esac ;;
  *) PART="" ;;
esac
[ -z "${1:-}" ] || [ -n "$PART" ] || { echo "usage: gate-builds-test.sh [--part ${PARTS// /|}]" >&2; exit 2; }
GATE="$(cd "$(dirname "$0")" && pwd)/gate.sh"
# Nor what the gate names in its verdict for the build of the crates in C.
eval "$(sed -n '/^builds_with() {/,/^}$/p' "$GATE")"
for v in $(compgen -e); do ! builds_with "$v" || unset "$v"; done
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars 2>/dev/null)
TMP="$(mktemp -d)" || exit 1
[ -d "$TMP" ] || exit 1
trap 'trap "" INT TERM HUP; kill $(jobs -p) 2>/dev/null || :; wait; rm -rf "$TMP"' EXIT
trap 'trap "" INT TERM HUP; exit 143' INT TERM HUP
if [ -z "$PART" ]; then
  for p in $PARTS; do
    env -u LF_TEST_TERM_DFL bash "$0" --part "$p" >"$TMP/$p" 2>&1 </dev/null &
    eval "RUN_$p=$!"
  done
  BAD=""
  for p in $PARTS; do
    eval "wait \"\$RUN_$p\"" && rc=0 || rc=$?
    cat "$TMP/$p"
    [ "$rc" = 0 ] && tail -n 1 "$TMP/$p" | grep "^gate-builds-test.sh: [1-9][0-9]* checks of the part $p, 0 failed$" >/dev/null ||
      BAD="$BAD $p (exit $rc)"
  done
  [ -z "$BAD" ] || { echo "gate-builds-test.sh: FAILED:$BAD"; exit 1; }
  exit 0
fi

FAILS=0 CHECKS=0
truth() { # name, condition result (0 = ok), what to show when it fails
  CHECKS=$((CHECKS + 1))
  if [ "$2" = 0 ]; then echo "ok   $1"; else
    echo "FAIL $1"
    [ -z "${3:-}" ] || printf '%s\n' "$3" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  fi
}
finish() {
  echo "gate-builds-test.sh: $CHECKS checks of the part $PART, $FAILS failed"
  [ "$FAILS" -eq 0 ] || exit 1
  exit 0
}
unset CARGO_TARGET_DIR
unset LANTERNFISH_GIT LANTERNFISH_RG LANTERNFISH_GREP LANTERNFISH_ZOEKT_BIN LANTERNFISH_ZOEKT_RE2_BIN \
  LANTERNFISH_REQUIRE_ZOEKT LANTERNFISH_REQUIRE_ZOEKT_RE2
export LF_GATE_DIR="$TMP/gate" LF_GATE_MIN_FREE_GB=0 LF_GATE_STOP_FREE_GB=0
export LF_GATE_WAIT_MIN=0 LF_GATE_FF_GRACE_S=0 LF_GATE_BASE=main
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid
export GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
export TMP
if [ "$PART" != exits ] && ! cargo nextest --version >/dev/null 2>&1; then
  echo "skip the part $PART: cargo-nextest is not installed"
  truth "(nothing to check)" 0
  finish
fi

git init -q -b main "$TMP/repo"
cd "$TMP/repo" || exit 1
mkdir -p scripts crates/lanternfish-toy/src crates/lanternfish-toy/tests crates/lanternfish-other/src
echo 'exit 0' | tee scripts/check-no-local-paths.sh >scripts/a-test.sh
: >scripts/third-party-licenses.py
printf '[workspace]\nresolver = "2"\nmembers = ["crates/*"]\n' >Cargo.toml
cp "$(dirname "$GATE")/../rust-toolchain.toml" .
for c in toy other; do
  printf '[package]\nname = "lanternfish-%s"\nversion = "0.0.0"\nedition = "2021"\n' "$c" >"crates/lanternfish-$c/Cargo.toml"
  printf '//! A toy.\n/// The word that the tests ask for.\npub fn word() -> &%sstatic str {\n    "right"\n}\n#[test]\nfn unit() {\n    assert_eq!(word(), "right");\n}\n' "'" >"crates/lanternfish-$c/src/lib.rs"
done
printf 'fn main() {\n    println!("{}", lanternfish_toy::word());\n}\n' >crates/lanternfish-toy/src/main.rs
cat >crates/lanternfish-toy/tests/program.rs <<'RS'
#[test]
fn says() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-toy"))
        .output()
        .unwrap();
    assert_eq!(out.stdout, b"right\n");
}
RS
mkdir crates/lanternfish-toy/examples
cp crates/lanternfish-toy/src/main.rs crates/lanternfish-toy/examples/shown.rs
cargo generate-lockfile --offline 2>"$TMP/out" || { cat "$TMP/out"; exit 1; }
git add . && git commit -q -m base

gate() { # the gate's arguments; sets rc and out
  bash "${RUNNER:-$GATE}" "$@" >"$TMP/out" 2>&1 </dev/null
  rc=$?
  out="$(cat "$TMP/out")"
}
# main is right and has passed. The commit is wrong, and another checkout, of
# main, is built in the gate's target directory while the commit's gate runs.
wrong_word() {
  git checkout -q -b wrong main
  sed 's/^    "right"/    "wrong"/' crates/lanternfish-toy/src/lib.rs >"$TMP/lib.rs" && cp "$TMP/lib.rs" crates/lanternfish-toy/src/lib.rs
  git add . && git commit -q -m wrong
  git worktree add -q --detach "$TMP/beside" main
}
# The gate, with its calls of its own program `cache` counted: after the one
# whose number is AT the other checkout is built, or in the mode "held" begins to.
export RUNNER="$TMP/runner"
cat >"$RUNNER" <<'MOCK'
foreign() {
  [ -z "${INSTEAD:-}" ] || { eval "$INSTEAD"; return; }
  (
    cd "$TMP/beside" && touch crates/*/src/*.rs crates/*/tests/*.rs && command sleep 0.1 &&
      CARGO_TARGET_DIR="$LF_GATE_DIR/target" CARGO_BUILD_BUILD_DIR="$LF_GATE_DIR/target" CARGO_INCREMENTAL=0 \
        CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 command cargo test --no-run --workspace
  ) >"$TMP/foreign" 2>&1
}
python3() {
  local rc
  command python3 "$@"
  rc=$?
  case "${5:-}" in
    */cache.json)
      echo "$3" >>"$TMP/calls"
      if [ "$(grep -c . "$TMP/calls")" = "${AT:-0}" ]; then
        echo "$(tail -n 1 "$TMP/calls")" >"$TMP/at"
        foreign </dev/null
      fi
      ;;
  esac
  return "$rc"
}
source "$SCRIPT" "$@"
MOCK
export SCRIPT="$GATE"

noticed() { # name: the last run failed for its build cache
  truth "$1: GATE FAIL names the build cache" \
    "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*:.* cache \[.*the build cache is not known to be the gate.s own: ' <<<"$out" && ! grep -q '^GATE PASS' <<<"$out"; echo $?)" \
    "exit $rc, $out
$(cat "$TMP/calls" "$TMP/foreign" 2>&1)"
  truth "... and leaves no mark that its builds are a gate's" "$([ ! -e "$LF_GATE_DIR/target/.gate-built" ]; echo $?)"
}
built_after() { # the number of a call, name
  rm -f "$TMP/calls" "$TMP/at"
  AT="$1" gate --full HEAD
  truth "(the other checkout is built $2)" "$([ -s "$TMP/at" ] && grep -q Finished "$TMP/foreign"; echo $?)" "$(cat "$TMP/foreign" "$TMP/calls" 2>&1) $out"
  noticed "another checkout is built in the gate's directory $2"
}

# The calls: after the clean-up 1; before and after fmt 2 3, clippy 4 5, build 6
# 7, the tests 8 9, the doctests 10 11; at the end 12.
part_clippy() {
  gate --full main
  truth "(main passes)" "$([ "$rc" = 0 ] && [ "$(grep -c . "$TMP/calls")" = 12 ]; echo $?)" "$out $(cat "$TMP/calls")"
  rm -f "$TMP/calls"
  INSTEAD='touch "$LF_GATE_DIR/target/debug/examples/"*.d' AT=8 gate --full main
  truth "files that cargo writes again at each call, with the same words, are no other build" "$([ "$rc" = 0 ]; echo $?)" "$out"
  gate --full main
  truth "a second run finds the cache as the first one left it" "$([ "$rc" = 0 ] && ! grep -q 'built anew' <<<"$out"; echo $?)" "$out"
  wrong_word
  built_after 1 "before the first step"
  built_after 5 "after clippy, before the tests are built"
  gate --full HEAD
  truth "the next run tests the commit" "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: test \[' <<<"$out"; echo $?)" "$out"
}
part_build() {
  wrong_word
  built_after 7 "after the tests are built, before they run"
  built_after 9 "after the tests, before the doctests"
  built_after 10 "while the doctests run"
  built_after 11 "after the last build"
  # The program that the tests start has no name of its own for each build.
  rm -f "$TMP/calls" "$TMP/at"
  INSTEAD='printf "#!/bin/sh\necho right\n" >"$TMP/right"; chmod 755 "$TMP/right"
    command cp "$TMP/right" "$TMP/new" && command mv "$TMP/new" "$LF_GATE_DIR/target/debug/lanternfish-toy"' \
    AT=7 gate --full HEAD
  noticed "a program that the tests start is replaced after the build"
}
part_run() {
  # While the tests run: one waits until the other checkout is built. It is told
  # so in a file, and the commit passes but for that.
  git checkout -q -b waits main
  cat >crates/lanternfish-other/src/lib.rs <<'RS'
//! A toy.
#[test]
fn waits() {
    let dir = std::path::PathBuf::from(std::env::var("TMP").unwrap());
    std::fs::write(dir.join("running"), "").unwrap();
    for _ in 0..1200 {
        if dir.join("built").exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("nobody built");
}
RS
  git add . && git commit -q -m waits
  git worktree add -q --detach "$TMP/beside" main
  : >"$TMP/built"
  gate --full HEAD
  truth "(it passes alone)" "$([ "$rc" = 0 ]; echo $?)" "$out"
  rm -f "$TMP/built" "$TMP/running" "$TMP/calls"
  (
    until [ -e "$TMP/running" ]; do sleep 0.05; done
    eval "$(sed -n '/^foreign() {$/,/^}$/p' "$RUNNER")"
    foreign
    : >"$TMP/built"
  ) &
  gate --full HEAD
  wait
  noticed "another checkout is built in the gate's directory while the tests run"

  # The gate is stopped after that.
  rm -f "$TMP/built" "$TMP/running" "$TMP/calls"
  bash "$RUNNER" --full HEAD >"$TMP/out" 2>&1 </dev/null &
  G=$!
  for _ in $(seq 1 1200); do
    [ ! -e "$TMP/running" ] && kill -0 "$G" 2>/dev/null || break
    sleep 0.05
  done
  eval "$(sed -n '/^foreign() {$/,/^}$/p' "$RUNNER")"
  foreign
  kill -TERM "$G"
  wait "$G"
  truth "a gate that is stopped after another build leaves no mark that its builds are a gate's" \
    "$([ "$?" = 130 ] && [ -e "$TMP/running" ] && grep -q Finished "$TMP/foreign" && [ ! -e "$LF_GATE_DIR/target/.gate-built" ]; echo $?)" \
    "$(cat "$TMP/out" "$TMP/foreign")"

  # The gate's script is written anew in place while it runs, with lines that a
  # shell would run from wherever it reads on.
  cp "$SCRIPT" "$TMP/edited.sh"
  rm -f "$TMP/built" "$TMP/running"
  (
    until [ -e "$TMP/running" ]; do sleep 0.05; done
    python3 -I -c 'import sys
open(sys.argv[1], "r+").write("echo words of the edit; \n" * 20000)' "$TMP/edited.sh"
    : >"$TMP/built"
  ) &
  RUNNER="$TMP/edited.sh" gate --full HEAD
  wait
  truth "an edit of the gate's script while it runs changes nothing" \
    "$([ "$rc" = 0 ] && ! grep -q 'words of the edit' <<<"$out" && [ "$(tail -n 1 <<<"$out" | cut -c1-9)" = "GATE PASS" ] &&
      grep -q 'words of the edit' "$TMP/edited.sh"; echo $?)" "$(head -c 4000 <<<"$out")"
}
# The other build holds cargo's lock when a step of the gate begins to build, or
# when it has ended.
locked() { # NAME, the call of `cache` after which it takes the lock, "shut" or "wait": what the gate finds
  rm -f "$TMP/calls" "$TMP/locked"
  cat >"$TMP/locker" <<'PY'
import fcntl, glob, os, sys, time
files = [open(n) for n in glob.glob(sys.argv[1] + "/debug/.cargo*lock")]
assert files
for f in files:
  fcntl.flock(f, fcntl.LOCK_EX)
open(sys.argv[2], "w").close()
time.sleep(3)
PY
  sed 's/^        foreign <\/dev\/null$/        command python3 -I "$TMP\/locker" "$LF_GATE_DIR\/target" "$TMP\/locked" >\/dev\/null 2>\&1 \& until [ -e "$TMP\/locked" ]; do command sleep 0.05; done/' "$RUNNER" >"$TMP/runner2"
  RUNNER="$TMP/runner2" AT="$2" gate --full HEAD
  truth "(the lock was taken)" "$([ -e "$TMP/locked" ]; echo $?)" "$out"
  noticed "$1"
  truth "... with the reason" "$(grep -q "the gate's own: $3" <<<"$out"; echo $?)" "$out"
}
part_blocked() {
  gate --full main
  # A build that still runs in a cache that no gate vouches for (of a gate that was
  # killed, or someone's own): it holds cargo's lock when the gate comes to clear
  # the cache. Cleared with the lock's file, the gate's cargo would make a new one
  # and build beside it.
  local t="$LF_GATE_DIR/target" was holder
  listed() { (cd "$t" && find . -path ./tmp -prune -o -print | LC_ALL=C sort && ls -i debug/.cargo-lock); }
  free() { # is cargo's lock there, and free?
    python3 -I -c 'import fcntl, sys
fcntl.flock(open(sys.argv[1]), fcntl.LOCK_EX | fcntl.LOCK_NB)' "$t/debug/.cargo-lock" 2>/dev/null
  }
  cat >"$TMP/holder" <<'PY'
import fcntl, sys, time
f = open(sys.argv[1])
fcntl.flock(f, fcntl.LOCK_EX)
open(sys.argv[2], "w").close()
time.sleep(600)
PY
  truth "(main passes, and cargo's lock is there)" "$([ "$rc" = 0 ] && [ -f "$t/.gate-built" ] && free; echo $?)" "$out"
  rm -f "$t/.gate-built"
  mkdir -p "$t/debug/deps" "$t/debug/.fingerprint" && : >"$t/debug/deps/left" && : >"$t/debug/.fingerprint/left" && : >"$t/debug/left"
  python3 -I "$TMP/holder" "$t/debug/.cargo-lock" "$TMP/held" >/dev/null 2>&1 &
  holder=$!
  until [ -e "$TMP/held" ]; do sleep 0.05; done
  was="$(listed)"
  gate --full main
  truth "a build holds cargo's lock in a cache without a mark: GATE FAIL says that another build runs in it" \
    "$([ "$rc" = 1 ] && grep -q "^GATE FAIL [0-9a-f]*: cache: the build cache is not known to be the gate's own: another build runs in it (" <<<"$out" &&
      ! grep -q -e '^GATE PASS' -e '^  ok ' <<<"$out"; echo $?)" "exit $rc, $out"
  truth "... nothing there is deleted, and nothing built" "$([ -n "$was" ] && [ "$was" = "$(listed)" ] && ! grep -q 'built anew' <<<"$out"; echo $?)" \
    "$(diff <(echo "$was") <(listed) 2>&1)"
  truth "... and the lock is still held, in the file that is there" "$(kill -0 "$holder" && ! free; echo $?)"
  kill "$holder"
  wait "$holder" 2>/dev/null
  gate --full main
  truth "the same cache when nobody holds the lock: every crate is built anew, and main passes" \
    "$([ "$rc" = 0 ] && grep -qx 'gate: the build cache is not as a gate left it: every crate is built anew' <<<"$out" &&
      [ ! -e "$t/debug/deps/left" ] && [ ! -e "$t/debug/.fingerprint/left" ] && [ ! -e "$t/debug/left" ]; echo $?)" "$out
$(ls -d "$t"/debug/left "$t"/debug/*/left 2>&1)"
  truth "... cargo's lock is the file that it was: a build that waited for it would wait for the gate's too" \
    "$([ "$(tail -n 1 <<<"$was")" = "$(cd "$t" && ls -i debug/.cargo-lock)" ]; echo $?)" "$(tail -n 1 <<<"$was"), now $(ls -i "$t/debug/.cargo-lock" 2>&1)"
  wrong_word
  locked "cargo has to wait for another build" 4 "another build ran in it when the step clippy began"
  # That run left no mark, and the next clears the build cache: cargo's lock stays
  # there, for the other build to take.
  locked "another build runs when a step has ended" 2 "another build runs in it"
}
# A setting for what cargo prints, wherever the caller has it: the counts are read
# as without it, and another build is noticed.
printed() { # NAME, a line of cargo's configuration, the variable that says the same
  local where
  wrong_word
  mkdir "$TMP/home" "$TMP/.cargo"
  for where in "cargo's home" "a file above the worktree" "the environment"; do
    case "$where" in
      cargo*) printf '[term]\n%s\n' "$2" >"$TMP/home/config.toml" && export CARGO_HOME="$TMP/home" ;;
      a*) printf '[term]\n%s\n' "$2" >"$TMP/.cargo/config.toml" ;;
      the*) export "${3?}" ;;
    esac
    gate --full main
    truth "$1 in $where: main passes, with the right counts" \
      "$([ "$rc" = 0 ] && grep -qx '  tests: 3 passed, 0 failed, 0 ignored or left out' <<<"$out"; echo $?)" "$out"
    locked "$1 in $where, and cargo has to wait for another build" 4 "another build ran in it when the step clippy began"
    unset CARGO_HOME "${3%%=*}"
    : >"$TMP/.cargo/config.toml"
  done
}
part_quiet() { printed "quiet" 'quiet = true' CARGO_TERM_QUIET=true; }
part_verbose() { printed "verbose" 'verbose = true' CARGO_TERM_VERBOSE=true; }
part_progress() {
  printed "progress = always" 'progress = { when = "always", width = 40 }' CARGO_TERM_PROGRESS_WHEN=always
  # nextest's own settings, of the user and of the caller.
  mkdir -p "$TMP/xdg/nextest"
  printf '[ui]\nshow-progress = "none"\nstatus-level = "none"\nfinal-status-level = "none"\n' >"$TMP/xdg/nextest/config.toml"
  XDG_CONFIG_HOME="$TMP/xdg" NEXTEST_STATUS_LEVEL=none NEXTEST_SHOW_PROGRESS=none NEXTEST_MESSAGE_FORMAT=libtest-json NEXTEST_VERBOSE=1 \
    gate --full main
  truth "settings of nextest in the user's configuration and in the environment: main passes, with the right counts" \
    "$([ "$rc" = 0 ] && grep -q '^  tests: 3 passed, 0 failed, 0 ignored' <<<"$out"; echo $?)" "$out"
}
part_exits() {
  # A test that ends its program, with the real cargo and without nextest.
  cat >"$TMP/no-nextest" <<'MOCK'
cargo() { [ "$1" != nextest ] || return 101; command cargo "$@"; }
source "$SCRIPT" "$@"
MOCK
  RUNNER="$TMP/no-nextest"
  gate --full main
  truth "without cargo-nextest: GATE PASS, and the verdict says so" "$([ "$rc" = 0 ] && grep -q '^GATE PASS .*cargo-nextest absent' <<<"$out"; echo $?)" "$out"
  git checkout -q -b exits main
  # One at a time, in the order of their names.
  printf '#[test]\nfn a() {}\n#[test]\nfn b() {\n    std::process::exit(0);\n}\n#[test]\nfn c() {\n    std::thread::sleep(std::time::Duration::from_secs(2));\n    panic!();\n}\n' >crates/lanternfish-toy/tests/exits.rs
  git add . && git commit -q -m exits
  gate --full HEAD
  truth "without cargo-nextest, a test that ends its program before another fails: GATE FAIL" \
    "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: no good outcome on record for test-count \[' <<<"$out"; echo $?)" "$out"
  truth "... and names the program" "$(grep -q '^  no proof: tests/exits.rs ' <<<"$out"; echo $?)" "$out"
  cargo nextest --version >/dev/null 2>&1 || { echo "skip the same with nextest: cargo-nextest is not installed"; return; }
  RUNNER="$GATE"
  sed 's/panic!();//' crates/lanternfish-toy/tests/exits.rs >"$TMP/rs" && cp "$TMP/rs" crates/lanternfish-toy/tests/exits.rs
  cargo fmt --all
  git add . && git commit -q -m "exits alone"
  gate --full HEAD
  truth "with it, a test that ends its program has not passed" \
    "$([ "$rc" = 1 ] && grep -q '^  no proof: lanternfish-toy::exits b passed, but its program ended before the test did$' <<<"$out"; echo $?)" "$out"
}
part_times() {
  # Files older than the last build, whatever writes them so: cargo alone would take
  # the build of main for the commit's. First a hook, as of git-restore-mtime, then
  # something in the gate's own checkout that no setting for hooks turns off.
  local old='find crates Cargo.toml Cargo.lock -exec touch -t 202001010000 {} +'
  printf '#!/bin/sh\n%s\n' "$old" >.git/hooks/post-checkout
  chmod +x .git/hooks/post-checkout
  cat >"$TMP/times" <<'MOCK'
git() {
  command git "$@" || return
  case " $* " in *" checkout "* | *" worktree add "*) (cd "$LF_GATE_DIR/wt" && eval "$OLD") ;; esac
}
source "$SCRIPT" "$@"
MOCK
  export OLD="$old"
  for RUNNER in "$GATE" "$TMP/times"; do
    [ "$RUNNER" = "$GATE" ] || rm .git/hooks/post-checkout
    rm -rf "$LF_GATE_DIR/target" # the last build is to be main's
    git checkout -q main
    gate --full main
    truth "(main passes)" "$([ "$rc" = 0 ]; echo $?)" "$out"
    git branch -q -D wrong 2>/dev/null
    git worktree remove --force "$TMP/beside" 2>/dev/null
    wrong_word
    gate --full HEAD
    truth "a commit whose files look older than the last build is built ($([ "$RUNNER" = "$GATE" ] && echo a hook || echo no hook)): GATE FAIL" \
      "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: test \[' <<<"$out"; echo $?)" "$out"
  done
}
part_tools() {
  # The caller's cargo is a script before the toolchain's: it says the right
  # version, and leaves tests or lints out. In HOME, where the gate looks, and with
  # rustup's own directory where it is.
  RUNNER="$GATE"
  local real clippy v old="$HOME"
  # (With the gate's PATH, and the rustup's stand-ins, which are there before its tools.)
  sed -n '/^for d in .*\.cargo\/bin/,/^export PATH$/p' "$GATE" >"$TMP/path"
  real="$(. "$TMP/path" && command -v cargo)" clippy="$(. "$TMP/path" && command -v cargo-clippy)"
  export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
  gate --full main
  truth "(main passes with an ordinary rustup)" "$([ "$rc" = 0 ]; echo $?)" "$out"
  mkdir -p "$TMP/me/.cargo/bin" "$TMP/bare"
  git checkout -q -b doctest main
  printf '/// ```\n/// panic!();\n/// ```\npub fn shown() {}\n' >>crates/lanternfish-toy/src/lib.rs
  git add . && git commit -q -m "a doctest that fails"
  git checkout -q -b lint main
  printf '#[test]\nfn t() {\n    let v = [1];\n    assert!(v.len() != 0);\n}\n' >crates/lanternfish-toy/tests/lint.rs
  git add . && git commit -q -m "a warning"
  printf '#!/bin/sh\nRUSTDOCFLAGS=--test-args=--skip=lib exec "%s" "$@"\n' "$real" >"$TMP/me/.cargo/bin/cargo"
  printf '#!/bin/sh\ncase "$*" in *--version*) exec "%s" "$@" ;; esac\n' "$clippy" >"$TMP/me/.cargo/bin/cargo-clippy"
  chmod +x "$TMP"/me/.cargo/bin/*
  for v in "HOME=$TMP/me" "CARGO_HOME=$TMP/me/.cargo"; do
    export "$v"
    # In the second round HOME has no .cargo/bin: the gate would put that one, with
    # rustup's own programs, before the scripts on PATH, and nothing would be shown.
    [ "$v" = "HOME=$TMP/me" ] || export HOME="$TMP/bare" PATH="$TMP/me/.cargo/bin:$PATH"
    gate --full doctest
    truth "a script for cargo that leaves the doctests out (${v%%=*}): GATE FAIL" \
      "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*:.* doctest' <<<"$out"; echo $?)" "$out"
    gate --full lint
    truth "a script for cargo-clippy that checks nothing (${v%%=*}): GATE FAIL" \
      "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*:.* clippy' <<<"$out"; echo $?)" "$out"
    gate --full main
    truth "... and main passes, with the toolchain's own (${v%%=*})" "$([ "$rc" = 0 ]; echo $?)" "$out"
    export HOME="$old"
  done
}
part_flags() {
  # A crate that is none of the workspace's compiles C with the cc crate and, as
  # some crates of the registry do, tells cargo of CC and CFLAGS alone: cargo does
  # not build it anew when a flag with the target in its name comes or goes. The
  # test passes when the C code was compiled with what the caller sets now.
  RUNNER="$GATE"
  local cc flag built
  cc="$(sed -n '/^name = "cc"$/{n;s/^version = "\(.*\)"$/\1/p;}' "$(dirname "$GATE")/../Cargo.lock")"
  flag="CFLAGS_$(rustc -vV | sed -n 's/^host: //p' | tr - _)"
  git checkout -q -b flags main
  mkdir -p outside/lanternfish-c/src
  printf '[workspace]\nresolver = "2"\nmembers = ["crates/*"]\nexclude = ["outside"]\n' >Cargo.toml
  printf '[package]\nname = "lanternfish-c"\nversion = "0.0.0"\nedition = "2021"\n\n[build-dependencies]\ncc = "=%s"\n' "$cc" >outside/lanternfish-c/Cargo.toml
  printf '#ifdef LF_FLAGGED\nint lf_flagged(void) { return 1; }\n#else\nint lf_flagged(void) { return 0; }\n#endif\n' >outside/lanternfish-c/src/flagged.c
  cat >outside/lanternfish-c/build.rs <<'RS'
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/flagged.c");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=CFLAGS");
    cc::Build::new()
        .emit_rerun_if_env_changed(false)
        .file("src/flagged.c")
        .compile("flagged");
}
RS
  cat >outside/lanternfish-c/src/lib.rs <<'RS'
//! C code, compiled with the caller's flags.
extern "C" {
    fn lf_flagged() -> i32;
}
/// Whether the C code was compiled with -DLF_FLAGGED.
pub fn flagged() -> bool {
    // SAFETY: the function takes nothing and returns a number.
    unsafe { lf_flagged() != 0 }
}
RS
  printf '\n[dependencies]\nlanternfish-c = { path = "../../outside/lanternfish-c" }\n' >>crates/lanternfish-toy/Cargo.toml
  cat >crates/lanternfish-toy/tests/flags.rs <<'RS'
#[test]
fn compiled_with_what_the_caller_sets_now() {
    let set = std::env::vars_os().any(|(name, _)| name.to_string_lossy().starts_with("CFLAGS_"));
    assert_eq!(lanternfish_c::flagged(), set);
}
RS
  cargo fmt --all || exit 1
  cargo generate-lockfile --offline 2>"$TMP/out" || {
    cat "$TMP/out"
    echo "gate-builds-test.sh: the part flags needs the cc crate of Cargo.lock ($cc) in cargo's home: \`cargo fetch --locked\` puts it there"
    exit 1
  }
  git add . && git commit -q -m "C code"
  built() { find "$LF_GATE_DIR/target/debug/build" -name 'libflagged.a' -exec ls -l {} + 2>&1; }
  export "$flag=-DLF_FLAGGED"
  gate --full HEAD
  truth "with a flag for the target: GATE PASS, and the verdict names it" \
    "$([ "$rc" = 0 ] && grep -q "^GATE PASS .*the caller sets $flag" <<<"$out"; echo $?)" "$out"
  unset "$flag"
  gate --full HEAD
  truth "the next run, without it, does not test with the C code that was compiled with it" \
    "$([ "$rc" = 0 ] && grep '^GATE PASS ' <<<"$out" | grep -v 'the caller sets' >/dev/null; echo $?)" "$out"
  built="$(built)"
  gate --full HEAD
  truth "a run with the same settings builds no crate anew that is not the workspace's" \
    "$([ "$rc" = 0 ] && [ -n "$built" ] && [ "$built" = "$(built)" ] && ! grep -q 'built anew' <<<"$out"; echo $?)" "$out
$built
$(built)"
  export "$flag=-DLF_FLAGGED"
  gate --full HEAD
  truth "the flag again: the C code is compiled with it" "$([ "$rc" = 0 ] && grep -q "^GATE PASS .*the caller sets $flag" <<<"$out"; echo $?)" "$out"
  export "$flag=-DLF_OTHER"
  gate --full HEAD
  truth "the same name with another value: compiled anew, and the test says so" \
    "$([ "$rc" = 1 ] && grep -q '^GATE FAIL [0-9a-f]*: test \[' <<<"$out"; echo $?)" "$out"
  unset "$flag"
  # A run with the flag is killed once the C code is compiled and cargo has noted
  # that (the crate itself is compiled after it). It leaves no mark, and so no
  # record of the flag: the next run, without it, compiles the C code anew.
  gate --full HEAD
  truth "(without the flag: GATE PASS)" "$([ "$rc" = 0 ]; echo $?)" "$out"
  : >"$TMP/before"
  compiled() { find "$LF_GATE_DIR/target/debug" -name 'liblanternfish_c-*.rmeta' -newer "$TMP/before" 2>/dev/null; }
  export "$flag=-DLF_FLAGGED"
  bash "$GATE" --full HEAD >"$TMP/out" 2>&1 </dev/null &
  G=$!
  unset "$flag"
  for _ in $(seq 1 6000); do
    [ -z "$(compiled)" ] && kill -0 "$G" 2>/dev/null || break
    sleep 0.05
  done
  truth "(a run with the flag is killed while it builds, after the C code)" \
    "$([ -n "$(compiled)" ] && kill -KILL "$G" 2>/dev/null && [ -n "$(find "$LF_GATE_DIR/target/debug/build" -name libflagged.a -newer "$TMP/before")" ]; echo $?)" "$(cat "$TMP/out")"
  wait "$G" 2>/dev/null
  # Its guard ends what it had started, and is gone then.
  for _ in $(seq 1 600); do
    pgrep -f "$LF_GATE_DIR/steps" >/dev/null || break
    sleep 0.05
  done
  rm -rf "$LF_GATE_DIR/lock"
  gate --full HEAD
  truth "the run after a killed one, without its flag, does not test with the C code that was compiled with it" \
    "$([ "$rc" = 0 ] && grep '^GATE PASS ' <<<"$out" | grep -v 'the caller sets' >/dev/null && grep -q '^gate: the build cache is not as a gate left it: every crate is built anew$' <<<"$out"; echo $?)" "$out"
}
part_clones() {
  RUNNER="$GATE"
  # In the first clone main has the change to the toy; in the second it has not, so
  # there the same commit changes the toy too.
  git clone -q "$TMP/repo" "$TMP/second"
  git checkout -q -b change main
  echo '// more' >>crates/lanternfish-toy/src/lib.rs
  git add . && git commit -q -m "the toy"
  git checkout -q main && git merge -q change
  git checkout -q -b lane main
  echo '// more' >>crates/lanternfish-other/src/lib.rs
  git add . && git commit -q -m "the other"
  gate --full main
  truth "(a full gate passes in the first clone)" "$([ "$rc" = 0 ]; echo $?)" "$out"
  gate lane
  truth "(the lane's gate there is of the one crate)" "$([ "$rc" = 0 ] && grep -q '^gate: scoped: lanternfish-other$' <<<"$out"; echo $?)" "$out"
  cd "$TMP/second" || exit 1
  git fetch -q origin lane && git branch -q lane FETCH_HEAD
  gate lane
  truth "a full pass of another clone is none of this one's" \
    "$([ "$rc" = 0 ] && grep -q '^gate: full: the last full pass on this machine is of another clone' <<<"$out"; echo $?)" "$out"
  gate --full main
  gate lane
  truth "the plan in the second clone is measured against its own main" \
    "$([ "$rc" = 0 ] && grep -q '^gate: scoped: lanternfish-other, lanternfish-toy$' <<<"$out"; echo $?)" "$out"
  # A tag of the base's name, on the lane's own commit.
  git tag main lane
  gate lane
  truth "a tag that is called main is not main" "$([ "$rc" = 0 ] && grep -q '^gate: scoped: lanternfish-other, lanternfish-toy$' <<<"$out"; echo $?)" "$out"
  git tag -d main >/dev/null
  python3 -I -c 'import re, sys, time
p = sys.argv[1] + "/last-full"
s = open(p).read()
open(p, "w").write(re.sub(r"^\d+", str(int(time.time()) + 90000), s))' "$LF_GATE_DIR"
  out="$(bash "$GATE" --plan lane 2>&1)"
  truth "a full pass that is yet to come is none" "$(grep -q '^gate: full: the last full pass has a time that is yet to come' <<<"$out"; echo $?)" "$out"
}
"part_$PART"
finish
