#!/usr/bin/env bash
# The tests whose behaviour depends on macOS, run on macOS.
#
#   scripts/macos-tests.sh                  every part, one after another
#   scripts/macos-tests.sh <part>...        only these parts
#   scripts/macos-tests.sh --plan           say what each part runs and what
#                                           is left out, and why (any system)
#
# The full gate (scripts/gate.sh --full) may run on Linux. This covers what
# Linux cannot: libproc, the BSD socket rules, a file system that folds case
# and Unicode normalisation, /var and /tmp as links into /private, flock and
# fsync on APFS, the admin group's rights on Homebrew's directories, the BSD
# tools, and bash 3.2. The job `macos` in .github/workflows/ci.yml runs each
# part on a runner of its own.
#
# Whole crates run. What is left out is named in LEFT_OUT, with the reason,
# so a new test program runs here without anyone adding it. A pass means
# that every test that was selected ran and passed. It is a failure when
#   - a crate or a test program named here does not exist;
#   - a crate of the workspace is in no part;
#   - a crate, or one of its test programs, has no test to run;
#   - nextest ran fewer tests than it had listed;
#   - a test passed by skipping itself, unless MAY_SKIP names it, or a
#     script test says it skipped a check, unless SCRIPT_MAY_SKIP allows it.
#
# Exit codes: 0 every test passed, 1 a failure, 2 usage, not macOS, or a
# tool is missing.
#
# Environment:
#   LF_MACOS_TESTS_LOGS  directory of the logs (default
#                        $HOME/.cache/lanternfish-macos-tests)
set -uo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went

PARTS="crates daemon server scripts"

# The crates of each part. Every workspace crate is in exactly one. The
# daemon and the server have the longest suites and run beside the rest.
crates_of() {
  case "$1" in
    crates) echo "lanternfish-client lanternfish-core lanternfish-corpus lanternfish-deps lanternfish-harness lanternfish-index lanternfish-mcp lanternfish-nav lanternfish-oracle lanternfish-queries lanternfish-scm" ;;
    daemon) echo "lanternfish-daemon" ;;
    server) echo "lanternfish-server" ;;
    *) return 1 ;;
  esac
}

# crate, test program, reason.
LEFT_OUT='
lanternfish-scm ado_live needs a live Azure DevOps organisation
lanternfish-scm bbdc_live needs a live Bitbucket Data Center
lanternfish-scm gerrit_live needs a live Gerrit
lanternfish-scm gitea_live needs a live Gitea
lanternfish-scm github_live needs a live GitHub organisation
lanternfish-scm gitlab_live needs a live GitLab
lanternfish-harness zoekt_fixtures needs the zoekt binaries, which are built by hand
lanternfish-nav calibrate a measurement, run by hand
lanternfish-daemon e2e_gitlab needs a GitLab in Docker
lanternfish-daemon e2e_stand needs the Docker stand
lanternfish-daemon sb_import_differential minutes of pattern matching in memory, over a fixture; nothing of the system is used
lanternfish-deps t0_cites needs the corpus mirrors
lanternfish-index nav_measure a measurement, run by hand
lanternfish-server alt_zoekt needs the zoekt binaries, which are built by hand
lanternfish-server alt_zoekt_re2 needs the zoekt binaries, which are built by hand
lanternfish-server deps_bytes compares two databases given by hand
lanternfish-server fuzz_canon minutes of seeded parsing in memory; nothing of the system is used
lanternfish-server fuzz_qs minutes of seeded parsing in memory; nothing of the system is used
'

# crate, test program (the crate's own name: its unit tests), test, reason.
# These say on their output that they skipped something, and may.
MAY_SKIP='
lanternfish-scm bbcloud_live live_workspace_contract needs a live Bitbucket Cloud; the program has offline tests too
lanternfish-harness lanternfish-harness zoekt::tests::zoekt_index_refuses_a_refreshed_mirror needs the zoekt binaries
'

# What a script test may say it skipped, as an extended pattern of the whole
# line. macOS gives its users the group staff, never one of their own, and it
# has no /dev/full.
SCRIPT_MAY_SKIP='^skip \[[^]]*\] (the user.s own private group: |full: no /dev/full here$)'

rows() { # table: its rows, without the empty ones
  printf '%s\n' "$1" | sed '/^ *$/d'
}
say() { echo "macos-tests: $*"; }
stop() { # message: usage, the wrong system, or a tool is missing
  echo "macos-tests: $*" >&2
  exit 2
}

# The shell and python test files scripts/gate.sh runs, by its patterns.
script_tests() {
  local d p
  for d in eval ops scripts; do
    [ -d "$d" ] || continue
    for p in 'test_*.py' 'test-*.sh' '*-test.sh'; do
      find "$d" -mindepth 1 -name "$p" || exit 1
    done
  done | LC_ALL=C sort -u
}

plan() { # part
  local c cr b why
  echo "$1:"
  if [ "$1" = scripts ]; then
    script_tests | sed 's/^/  /'
    return
  fi
  for c in $(crates_of "$1"); do
    echo "  $c"
    rows "$LEFT_OUT" | while read -r cr b why; do
      [ "$cr" != "$c" ] || echo "    without $b: $why"
    done
  done
}

cd "$(dirname "$0")/.." || exit 2

PLAN=0
CHOSEN=""
for a in "$@"; do
  case "$a" in
    --plan) PLAN=1 ;;
    *)
      case " $PARTS " in
        *" $a "*) CHOSEN="$CHOSEN $a" ;;
        *) stop "no such part: $a (parts: $PARTS)" ;;
      esac
      ;;
  esac
done
[ -n "$CHOSEN" ] || CHOSEN="$PARTS"

if [ "$PLAN" = 1 ]; then
  for part in $CHOSEN; do plan "$part" || exit 1; done
  echo "Doctests are left out: they are examples in comments, and none depends on the system."
  exit 0
fi

for d in /opt/homebrew/opt/rustup/bin "$HOME/.cargo/bin" /opt/homebrew/bin; do
  [ -d "$d" ] && PATH="$d:$PATH"
done
export PATH

OS="$(uname -s)"
[ "$OS" = Darwin ] ||
  stop "these tests need macOS, and this is $OS. Nothing was run. (On Linux: scripts/gate.sh)"

# ---- the tools, where the product looks for them
for t in cargo python3; do
  command -v "$t" >/dev/null 2>&1 || stop "$t is not on PATH"
done
cargo nextest --version >/dev/null 2>&1 ||
  stop "cargo-nextest is missing (CONTRIBUTING.md, What you need)"
for t in git rg ggrep; do
  [ -x "/opt/homebrew/bin/$t" ] ||
    stop "/opt/homebrew/bin/$t is missing: brew install git ripgrep grep"
done
V="$(/opt/homebrew/bin/git --version | sed -n 's/^git version \([0-9][0-9]*\)\.\([0-9][0-9]*\).*/\1 \2/p')"
V="${V:-0 0}"
[ $((${V% *} * 1000 + ${V#* })) -ge 2046 ] ||
  stop "/opt/homebrew/bin/git is older than 2.46, or did not say its version"
case "$(/opt/homebrew/bin/ggrep --version 2>/dev/null)" in
  *"GNU grep"*) ;;
  *) stop "/opt/homebrew/bin/ggrep is not GNU grep" ;;
esac

# ---- the settings of the run
# Under a git hook GIT_DIR is set, and tests make repositories. Settings of
# nextest's, among them retries and another profile, do not reach the run.
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars 2>/dev/null)
for v in $(env | sed -n 's/^\(NEXTEST_[A-Z0-9_]*\)=.*/\1/p'); do unset "$v"; done
umask 022
export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export CARGO_TERM_COLOR=never NO_COLOR=1
# As the gate: the disk guard of the oracle and the harness, over fixtures.
export LANTERNFISH_MIN_FREE_GB="${LANTERNFISH_MIN_FREE_GB:-2}"
LOGS="${LF_MACOS_TESTS_LOGS:-$HOME/.cache/lanternfish-macos-tests}"
mkdir -p "$LOGS" || stop "cannot make $LOGS"
LOGS="$(cd "$LOGS" && pwd -P)" || exit 2

FAILED=""
RAN=0
failed() { # part, message
  echo "  FAIL  $1: $2"
  case " $FAILED " in *" $1 "*) ;; *) FAILED="$FAILED $1" ;; esac
}

# ---- the names: every crate in one part, every row on a crate that runs
MEMBERS="$LOGS/members.json"
cargo metadata --no-deps --format-version 1 >"$MEMBERS" ||
  { say "cargo metadata failed"; exit 1; }
PLACED=""
for part in $PARTS; do
  [ "$part" = scripts ] || PLACED="$PLACED $(crates_of "$part")"
done
python3 -I - "$MEMBERS" "$PLACED" "$LEFT_OUT" "$MAY_SKIP" <<'PY' || exit 1
import collections, json, sys
members = {p["name"] for p in json.load(open(sys.argv[1]))["packages"]}
placed = collections.Counter(sys.argv[2].split())
bad = ["%s is named here and is not a crate of the workspace" % c for c in sorted(set(placed) - members)]
bad += ["%s is a crate of the workspace and in no part" % c for c in sorted(members - set(placed))]
bad += ["%s is in more than one part" % c for c, n in sorted(placed.items()) if n > 1]
for name, table, words in ("LEFT_OUT", sys.argv[3], 3), ("MAY_SKIP", sys.argv[4], 4):
    for row in table.splitlines():
        if not row.strip():
            continue
        if len(row.split()) < words:
            bad.append("%s: a row without a reason: %s" % (name, row.strip()))
        elif row.split()[0] not in placed:
            bad.append("%s: no such crate: %s" % (name, row.strip()))
for b in bad:
    print("macos-tests: " + b)
sys.exit(1 if bad else 0)
PY

run_crates() { # part
  local part="$1" log="$LOGS/$1.log" list="$LOGS/$1.json" want="$LOGS/$1.expected"
  local c cr b why args="" filter="" rc n
  for c in $(crates_of "$part"); do args="$args -p $c"; done
  while read -r cr b why; do
    case " $(crates_of "$part") " in
      *" $cr "*) filter="$filter${filter:+ | }(package(=$cr) & binary(=$b))" ;;
    esac
  done < <(rows "$LEFT_OUT")
  filter="${filter:+not ($filter)}"
  filter="${filter:-all()}"
  rm -f "$log" "$list" "$want"

  echo "== list: cargo nextest list$args -E '$filter'" >"$log"
  # shellcheck disable=SC2086
  if ! cargo nextest list $args --message-format json -E "$filter" >"$list" 2>>"$log"; then
    tail -30 "$log"
    failed "$part" "the tests could not be built and listed"
    return
  fi
  if ! python3 -I - "$list" "$want" "$(crates_of "$part")" "$LEFT_OUT" "$MAY_SKIP" <<'PY'; then
import collections, json, sys
suites = json.load(open(sys.argv[1]))["rust-suites"].values()
crates = sys.argv[3].split()
left = [r.split()[:2] for r in sys.argv[4].splitlines() if r.strip()]
may = [r.split()[:3] for r in sys.argv[5].splitlines() if r.strip()]
def program(s): # a crate's unit tests go by the crate's name
    return s["package-name"] if s["kind"] == "lib" else s["binary-name"]
bad, runs, ignored, tests = [], collections.Counter(), [], set()
for s in suites:
    crate, name = s["package-name"], program(s)
    if [crate, name] in left:
        continue
    n = 0
    for t, case in s["testcases"].items():
        tests.add((crate, name, t))
        if case["filter-match"]["status"] == "matches":
            n += 1
        elif case["ignored"]:
            ignored.append("%s %s" % (s["binary-id"], t))
        else:
            bad.append("%s %s was filtered out" % (s["binary-id"], t))
    runs[crate] += n
    if s["kind"] == "test" and n == 0:
        bad.append("test program %s has no test to run" % s["binary-id"])
for c in crates:
    if not runs[c]:
        bad.append("crate %s has no test to run" % c)
known = {(s["package-name"], program(s)) for s in suites}
for c, b in left:
    if c in crates and (c, b) not in known:
        bad.append("LEFT_OUT names a test program that does not exist: %s %s" % (c, b))
for c, b, t in may:
    if c in crates and (c, b, t) not in tests:
        bad.append("MAY_SKIP names a test that does not exist: %s %s %s" % (c, b, t))
for c in crates:
    print("  %5d  %s" % (runs[c], c))
if ignored:
    print("  not run, each marked #[ignore] in its source:")
    for i in sorted(ignored):
        print("         " + i)
for b in bad:
    print("macos-tests: " + b)
open(sys.argv[2], "w").write("%d\n" % sum(runs.values()))
sys.exit(1 if bad else 0)
PY
    failed "$part" "the selection is not whole; nothing of it was run"
    return
  fi

  echo "== run: cargo nextest run$args -E '$filter'" >>"$log"
  # The output of a test that passed is kept, to see one that skipped itself.
  # shellcheck disable=SC2086
  cargo nextest run $args --no-fail-fast --no-tests=fail --retries 0 --success-output immediate \
    -E "$filter" >>"$log" 2>&1
  rc=$?
  n="$(cat "$want")"
  if python3 -I - "$log" "$n" "$MAY_SKIP" <<'PY'; then
import re, sys
want = int(sys.argv[2])
may = set()
for r in sys.argv[3].splitlines():
    if r.strip():
        crate, binary, test = r.split()[:3]
        may.add((crate if binary == crate else crate + "::" + binary, test))
# How the tests of this repository say so.
SKIP = re.compile(r" *(skip|skipped|skipping) ?:|.*: .*\bskipped$|.*; skipping$|.* is not run:", re.I)
bad, summary, last, started = [], None, None, False
for line in open(sys.argv[1], errors="replace"):
    line = line.rstrip("\n")
    if line.startswith("== run: "):
        started = True
    if not started:
        continue
    m = re.match(r" +([A-Z][A-Z+-]*(?: [A-Z]+)*) \[ *>?[0-9.]+s\] (?:\( *\d+/\d+\) )?(\S+) (\S+)$", line)
    if m:
        last = (m.group(2), m.group(3))
        if m.group(1) not in ("PASS", "SLOW", "LEAK"):
            bad.append("%s %s %s" % (m.group(1), last[0], last[1]))
        continue
    m = re.match(r" +Summary \[.*\] +(\d+)(?:/\d+)? tests? run: (\d+) passed", line)
    if m:
        summary = (int(m.group(1)), int(m.group(2)))
        break
    if SKIP.match(line) and last not in may:
        bad.append("%s %s skipped itself: %s" % ((last or ("?", "?")) + (line.strip(),)))
if summary is None:
    bad.append("nextest printed no summary")
elif summary != (want, want):
    bad.append("%d tests listed, %d run, %d passed" % ((want,) + summary))
for b in dict.fromkeys(bad):
    print("macos-tests: " + b)
sys.exit(1 if bad else 0)
PY
    if [ "$rc" -eq 0 ]; then
      echo "  ok    $part: $n tests run"
      RAN=$((RAN + n))
      return
    fi
  fi
  failed "$part" "cargo nextest exit $rc (log $log)"
}

run_scripts() {
  local log="$LOGS/scripts.log" one="$LOGS/scripts.one" f n=0 bad=0 rc skipped files
  files="$(script_tests)" || {
    failed scripts "the test files could not be listed"
    return
  }
  : >"$log"
  while IFS= read -r f; do
    [ -n "$f" ] || continue
    n=$((n + 1))
    echo "== $f" >>"$log"
    # macOS's own bash, 3.2, whatever bash is first on PATH.
    case "$f" in
      *.py) python3 -I "$f" >"$one" 2>&1 </dev/null ;;
      *) BASH_UNDER_TEST=/bin/bash /bin/bash "$f" >"$one" 2>&1 </dev/null ;;
    esac
    rc=$?
    cat "$one" >>"$log"
    echo "== $f: exit $rc" >>"$log"
    # unittest's own words for it are "OK (skipped=1)".
    skipped="$(grep -E '^(skip |OK \(skipped=)' "$one" | grep -vE "$SCRIPT_MAY_SKIP")"
    if [ "$rc" -eq 0 ] && [ -z "$skipped" ]; then
      echo "  ok    $f"
    elif [ "$rc" -eq 0 ]; then
      echo "  FAIL  $f: skipped a check"
      printf '%s\n' "$skipped" | sed 's/^/          /'
      bad=$((bad + 1))
    else
      echo "  FAIL  $f: exit $rc"
      bad=$((bad + 1))
    fi
  done <<<"$files"
  rm -f "$one"
  if [ "$n" -eq 0 ]; then
    failed scripts "no test file was found under eval, ops and scripts"
  elif [ "$bad" -ne 0 ]; then
    failed scripts "$bad of $n test files (log $log)"
  else
    echo "  ok    scripts: $n test files run"
    RAN=$((RAN + n))
  fi
}

for part in $CHOSEN; do
  say "$part"
  if [ "$part" = scripts ]; then run_scripts; else run_crates "$part"; fi
done
if [ -n "$FAILED" ]; then
  say "FAIL:$FAILED ($RAN tests ran in the parts that passed)"
  exit 1
fi
say "PASS: $RAN tests run (${CHOSEN# })"
