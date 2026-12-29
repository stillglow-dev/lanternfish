#!/usr/bin/env bash
# Tests of scripts/macos-tests.sh that need no macOS and no build: what it
# refuses, and that it never passes when a test did not run. A copy of the
# script runs in a throwaway repository, with stand-ins for uname, cargo and
# the Homebrew tools; the copy differs only in Homebrew's prefix and in one
# more row in each of its two tables. The last
# checks read the real tree: the names in the script, and when and how
# .github/workflows/ci.yml runs it. What ci.yml asks the API is tested in
# macos-results-test.sh.
set -uo pipefail
export LC_ALL=C

# Under a git hook GIT_DIR is set, and the script would see the caller's.
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars 2>/dev/null)
unset LF_MACOS_TESTS_LOGS BASH_ENV ENV CDPATH

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
SCRIPT="$ROOT/scripts/macos-tests.sh"
TMP="$(mktemp -d)" || exit 1
[ -d "$TMP" ] || exit 1
TMP="$(cd "$TMP" && pwd -P)"
trap 'rm -rf "$TMP"' EXIT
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
lacks() { # name, output, pattern the output must not hold
  if grep -q -- "$3" <<<"$2"; then
    echo "FAIL $1:"
    printf '%s\n' "$2" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  else
    echo "ok   $1"
  fi
}

# ---- the stand-ins
BREW="$TMP/brew"
mkdir -p "$BREW/bin" "$TMP/home" "$TMP/repo/scripts" "$TMP/repo/ops"
sed "s|/opt/homebrew|$BREW|g" "$SCRIPT" | awk '{ print }
  $0 == "LEFT_OUT=\047" { print "lanternfish-client out a row of this test" }
  $0 == "MAY_SKIP=\047" { print "lanternfish-client both two a row of this test" }' >"$TMP/repo/scripts/macos-tests.sh"
if grep -q /opt/homebrew "$TMP/repo/scripts/macos-tests.sh" || ! grep -q "$BREW/bin" "$TMP/repo/scripts/macos-tests.sh"; then
  echo "FAIL the copy still names the real Homebrew prefix"
  exit 1
fi
stub() { # name, body
  printf '#!/bin/bash\n%s\n' "$2" >"$BREW/bin/$1"
  chmod 755 "$BREW/bin/$1"
}
# shellcheck disable=SC2016
stub uname 'echo "${FAKE_OS:-Darwin}"'
# Any git command but --version goes to the real one.
stub git "[ \"\${1:-}\" = --version ] || exec '$(command -v git)' \"\$@\"
echo \"git version \${FAKE_GIT:-2.52.0}\""
stub find "'$(command -v find)' \"\$@\"
[ -z \"\${FAKE_FIND:-}\" ]"
stub rg 'echo ripgrep 15.1.0'
# shellcheck disable=SC2016
stub ggrep 'echo "${FAKE_GREP:-ggrep (GNU grep) 3.12}"'

# The workspace of the stand-in cargo is the script's own list of crates,
# each with unit tests and one test program, and every program LEFT_OUT and
# MAY_SKIP name. SCENARIO changes one thing.
cat >"$BREW/bin/cargo" <<'STUB'
#!/bin/bash
echo "$*" >>"$FAKE/calls"
case "$1 ${2:-}" in
  "nextest --version") [ "$SCENARIO" != no-nextest ] || exit 101; echo "cargo-nextest 0.9.152"; exit 0 ;;
esac
exec python3 -I "$FAKE/cargo.py" "$SCENARIO" "$FAKE/script" "$@"
STUB
chmod 755 "$BREW/bin/cargo"
cp "$TMP/repo/scripts/macos-tests.sh" "$TMP/script"
cat >"$TMP/cargo.py" <<'PY'
import json, re, sys
scenario, script, args = sys.argv[1], open(sys.argv[2]).read(), sys.argv[3:]
crates = re.findall(r'^    [a-z]+\) echo "([^"]+)" ;;$', script, re.M)
crates = " ".join(crates).split()
def table(name):
    body = re.search(r"^%s='\n(.*?)'$" % name, script, re.M | re.S).group(1)
    return [r.split() for r in body.splitlines() if r.strip()]
left, may = table("LEFT_OUT"), table("MAY_SKIP")
if args[0] == "metadata":
    if scenario == "new-crate":
        crates = crates + ["lanternfish-new"]
    if scenario == "gone-crate":
        crates = [c for c in crates if c != "lanternfish-client"]
    print(json.dumps({"packages": [{"name": c} for c in crates]}))
    sys.exit(0)
chosen = [args[i + 1] for i, a in enumerate(args) if a == "-p"]
suites = {}
def add(crate, binary, tests):
    unit = binary == crate
    out = [binary, crate] in [[b, c] for c, b in (r[:2] for r in left)]
    match = {"status": "matches"}
    s = suites.setdefault(crate if unit else crate + "::" + binary, {
        "package-name": crate, "binary-name": binary.replace("-", "_") if unit else binary,
        "binary-id": crate if unit else crate + "::" + binary,
        "kind": "lib" if unit else "test", "status": "skipped" if out else "listed", "testcases": {}})
    for t in tests if not out else ():
        s["testcases"][t] = {"ignored": False, "filter-match": match}
for c in chosen:
    add(c, c, ["unit"])
    add(c, "both", ["one"] if scenario == "gone-may-skip" else ["one", "two"])
for c, b in (r[:2] for r in left):
    if c in chosen and not (scenario == "gone-program" and [c, b] == left[0][:2]):
        add(c, b, ["any"])
for c, b, t in (r[:3] for r in may):
    if c in chosen and not (scenario == "gone-may-skip" and [c, b, t] == may[0][:3]):
        add(c, b, [t])
first = suites[chosen[0] + "::both"]["testcases"]
if scenario == "empty-program":
    first.clear()
if scenario == "empty-crate":
    del suites[chosen[0] + "::both"]
    suites[chosen[0]]["testcases"].clear()
if scenario == "filtered":
    first["one"]["filter-match"] = {"status": "mismatch", "reason": "default-filter"}
if scenario == "ignored":
    first["three"] = {"ignored": True, "filter-match": {"status": "mismatch", "reason": "ignored"}}
if args[1] == "list":
    if scenario == "no-build":
        print("error: could not compile", file=sys.stderr)
        sys.exit(101)
    print(json.dumps({"rust-suites": suites}))
    sys.exit(0)
assert args[1] == "run" and "--no-fail-fast" in args and "--no-tests=fail" in args, args
assert args[args.index("--retries") + 1] == "0", args
runs = [(i, t) for i, s in suites.items() for t, k in s["testcases"].items() if k["filter-match"]["status"] == "matches"]
if scenario == "fewer":
    runs.pop()
passed = len(runs)
for n, (i, t) in enumerate(runs, 1):
    word = "PASS"
    if scenario == "fails" and n == 2:
        word, passed = "FAIL", passed - 1
    print("%12s [   0.010s] (%d/%d) %s %s" % (word, n, len(runs), i, t))
    if (scenario == "skips" and n == 2) or [i, t] in [[r[0] if r[0] == r[1] else r[0] + "::" + r[1], r[2]] for r in may]:
        print("  stderr \u2500\u2500\u2500\n    skipped: no such thing here\n")
    if scenario == "skipping" and n == 2:
        print("  stderr \u2500\u2500\u2500\n    SOME_THING not set; skipping\n")
if scenario != "no-summary":
    print("     Summary [   0.310s] %d tests run: %d passed%s, 0 skipped" % (len(runs), passed, ", 1 failed" if passed < len(runs) else ""))
sys.exit(100 if passed < len(runs) else 0)
PY

printf 'exit 0\n' >"$TMP/repo/scripts/good-test.sh"
printf 'import sys\nsys.exit(0)\n' >"$TMP/repo/ops/test_good.py"

run() { # scenario, arguments: sets out and rc
  local s="$1"
  shift
  : >"$TMP/calls"
  out="$(HOME="$TMP/home" FAKE="$TMP" SCENARIO="$s" /bin/bash "$TMP/repo/scripts/macos-tests.sh" "$@" 2>&1)"
  rc=$?
}

# ---- before anything runs
FAKE_OS=Linux run good
check "another system is refused" 2 "$rc" "$out" "need macOS, and this is Linux. Nothing was run"
lacks "... before cargo is called" "$(cat "$TMP/calls")" .
run good nosuch
check "a part that does not exist is refused" 2 "$rc" "$out" "no such part: nosuch"
FAKE_OS=Linux run good --plan
check "--plan answers on any system" 0 "$rc" "$out" "^  lanternfish-client$"
run no-nextest crates
check "without cargo-nextest it stops" 2 "$rc" "$out" "cargo-nextest is missing"
FAKE_GIT=2.45.9 run good crates
check "git 2.45 is refused" 2 "$rc" "$out" "older than 2.46"
FAKE_GIT="3.0.1 (x)" run good crates
check "git 3.0 is not older" 0 "$rc" "$out" "PASS"
FAKE_GREP="grep (BSD grep, GNU compatible) 2.6.0-FreeBSD" run good crates
check "a ggrep that is BSD's is refused" 2 "$rc" "$out" "not GNU grep"
mv "$BREW/bin/rg" "$TMP/rg"
run good crates
check "a missing ripgrep is refused" 2 "$rc" "$out" "brew/bin/rg is missing"
mv "$TMP/rg" "$BREW/bin/rg"

# ---- the names
run new-crate crates
check "a crate in no part fails" 1 "$rc" "$out" "lanternfish-new is a crate of the workspace and in no part"
run gone-crate crates
check "a crate that does not exist fails" 1 "$rc" "$out" "lanternfish-client is named here and is not a crate"
lacks "... and nothing is run" "$(cat "$TMP/calls")" "nextest run"

# ---- the selection
run no-build crates
check "a build that fails is a failure" 1 "$rc" "$out" "could not be built and listed"
for c in "empty-program|::both has no test to run" "empty-crate|crate lanternfish-client has no test to run" \
  "filtered|::both one was filtered out" "gone-program|LEFT_OUT names a test program that does not exist" \
  "gone-may-skip|MAY_SKIP names a test that does not exist"; do
  run "${c%%|*}" crates
  check "${c%%|*} fails" 1 "$rc" "$out" "${c#*|}"
done
run empty-crate crates
lacks "... and nothing is run" "$(cat "$TMP/calls")" "nextest run"
run gone-program crates
check "... with the name" 1 "$rc" "$out" "does not exist: lanternfish-client out$"
run ignored crates
check "an ignored test is named" 0 "$rc" "$out" "lanternfish-client::both three"

# ---- the run
run good
check "every test passed" 0 "$rc" "$out" "^macos-tests: PASS: [1-9][0-9]* tests run (crates daemon server scripts)$"
check "... a row for each part" 0 "$rc" "$out" "^  ok    server: [1-9][0-9]* tests run$"
run good daemon
check "one part alone" 0 "$rc" "$out" "tests run (daemon)$"
lacks "... runs no other" "$(cat "$TMP/calls")" "lanternfish-client"
run fails crates
check "a failing test fails" 1 "$rc" "$out" "^macos-tests: FAIL lanternfish-client"
check "... and the part is named" 1 "$rc" "$out" "^macos-tests: FAIL: crates"
run fewer crates
check "fewer tests than listed fail" 1 "$rc" "$out" "tests listed, .* run"
run no-summary crates
check "a run without a summary fails" 1 "$rc" "$out" "printed no summary"
run skips crates
check "a test that skipped itself fails" 1 "$rc" "$out" "skipped itself: skipped: no such thing here"
run skipping crates
check "... in the other words tests use" 1 "$rc" "$out" "skipped itself: SOME_THING not set; skipping"
run good crates
check "... unless it may" 0 "$rc" "$out" "PASS"
check "... and what is left out is not asked for" 0 "$rc" "$(cat "$TMP/calls")" "nextest run .*not (.*(package(=lanternfish-client) & binary(=out))"
run fails crates daemon
check "a later part runs after one that failed" 1 "$rc" "$out" "lanternfish-daemon$"

# ---- the script tests
export FAKE_FIND=fails
run good scripts
check "test files that cannot all be listed fail" 1 "$rc" "$out" "FAIL  scripts: the test files could not be listed"
unset FAKE_FIND
printf 'exit 3\n' >"$TMP/repo/ops/bad-test.sh"
run good scripts
check "a test file that fails" 1 "$rc" "$out" "FAIL  ops/bad-test.sh: exit 3"
check "... does not stop the others" 1 "$rc" "$out" "ok    scripts/good-test.sh"
printf 'echo "skip the other half: no such tool"\n' >"$TMP/repo/ops/bad-test.sh"
run good scripts
check "a test file that skipped a check fails" 1 "$rc" "$out" "FAIL  ops/bad-test.sh: skipped a check"
check "... and says which" 1 "$rc" "$out" "^ *skip the other half: no such tool$"
printf 'echo "OK (skipped=2)"\n' >"$TMP/repo/ops/bad-test.sh"
run good scripts
check "... in unittest's words too" 1 "$rc" "$out" "OK (skipped=2)"
printf 'echo "skip [sh] the user'"'"'s own private group: not named after it"\n' >"$TMP/repo/ops/bad-test.sh"
run good scripts
check "... unless every Mac skips it" 0 "$rc" "$out" "ok    ops/bad-test.sh"
printf 'echo "skip [sh] full: no /dev/full here"\n' >"$TMP/repo/ops/bad-test.sh"
run good scripts
check "... as a full disk: macOS has no /dev/full" 0 "$rc" "$out" "ok    ops/bad-test.sh"
# Nothing but these two lines, whole and as they are written.
for w in "skip [sh] another check: no such tool" \
  "skip [sh] full: no /dev/full here, and no such tool" \
  "skip [sh] full: no such tool" \
  "skip [sh] the user's own private group, and another check" \
  "skip the user's own private group: not named after it" \
  "skip full: no /dev/full here" \
  "skip [sh the user's own private group: not named after it" \
  "skip [sh] another check; [sh] full: no /dev/full here" \
  "skip another check, then skip [sh] full: no /dev/full here"; do
  printf 'echo "%s"\n' "$w" >"$TMP/repo/ops/bad-test.sh"
  run good scripts
  check "... and not: $w" 1 "$rc" "$out" "FAIL  ops/bad-test.sh: skipped a check"
done
rm "$TMP/repo/ops/bad-test.sh" "$TMP/repo/ops/test_good.py" "$TMP/repo/scripts/good-test.sh"
run good scripts
check "no test file at all fails" 1 "$rc" "$out" "no test file was found"

# ---- the real tree
plan="$(bash "$SCRIPT" --plan 2>&1)"
for d in "$ROOT"/crates/*/; do
  c="$(basename "$d")"
  check "$c is in one part" 0 0 "$(grep -c "^  $c\$" <<<"$plan")" '^1$'
done
# The pairs of crate and program under "without" exist as files.
while read -r c b; do
  [ -f "$ROOT/crates/$c/tests/$b.rs" ] || {
    echo "FAIL left out, and there is no crates/$c/tests/$b.rs"
    FAILS=$((FAILS + 1))
  }
done < <(awk '/^  [a-z]/ { c = $1 } /^    without / { sub(":", "", $2); print c, $2 }' <<<"$plan")
lacks "all of lanternfish-client runs" "$(sed -n '/^  lanternfish-client$/{n;p;}' <<<"$plan")" without
want="$(cd "$ROOT" && python3 -I -c '
from pathlib import Path
print("\n".join(sorted({str(p) for d in ("eval", "ops", "scripts")
    for pat in ("test_*.py", "test-*.sh", "*-test.sh") for p in Path(d).rglob(pat)})))')"
if [ "$(sed -n '/^scripts:$/,/^Doctests/p' <<<"$plan" | sed -n 's/^  //p')" = "$want" ]; then
  echo "ok   it runs the script tests the gate runs"
else
  echo "FAIL its script tests are not the gate's"
  FAILS=$((FAILS + 1))
fi
parts="$(sed -n 's/^PARTS="\(.*\)"$/\1/p' "$SCRIPT" | sed 's/ /, /g')"
check "ci.yml runs every part" 0 0 "$(cat "$ROOT/.github/workflows/ci.yml")" "^        part: \[$parts\]\$"

# ---- when ci.yml runs them
CI="$ROOT/.github/workflows/ci.yml"
job() { awk -v want="  $1:" '/^  [A-Za-z0-9_-]+:$/ { in_job = ($0 == want) } /^[^ #]/ { in_job = 0 } in_job' "$CI"; }
weekly="17 6 * * 0"
daily="13 3,5,9,21 * * *"
check "the gate stays weekly, the macOS tests are tried several times a day" 0 0 \
  "$(sed -n 's/^    - cron: "\(.*\)"$/\1/p' "$CI" | tr '\n' '|')" "^17 6 \* \* 0|13 3,5,9,21 \* \* \*|\$"
gate_job="$(job gate)"
needed="$(job macos-needed)"
macos="$(job macos)"
check "... the gate on the weekly one only" 0 0 "$gate_job" \
  "^    if: \${{ (github.event_name == 'schedule' && github.event.schedule == '$(sed 's/\*/\\*/g' <<<"$weekly")') || inputs.full }}\$"
check "... the question on the daily ones only" 0 0 "$needed" \
  "^    if: \${{ github.event_name == 'schedule' && github.event.schedule != '$(sed 's/\*/\\*/g' <<<"$weekly")' }}\$"
check "... and the Macs after it, or by hand" 0 0 "$macos" \
  "^    if: \${{ !cancelled() && ((github.event_name == 'schedule' && needs.macos-needed.outputs.run == 'true') || inputs.macos) }}\$"
check "... which waits for it" 0 0 "$macos" '^    needs: macos-needed$'
check "the step the question reads is the tests" 0 0 "$macos" '^      - name: tests$'
# gate-builds-test.sh resolves a crate of Cargo.lock offline, and the part
# scripts builds nothing that would have fetched it.
check "the crates are fetched before the tests" 0 0 \
  "$(grep -n -e '^        run: cargo fetch --locked$' -e '^      - name: tests$' <<<"$macos" | sed 's/^[0-9]*: *//' | tr '\n' '|')" \
  '^run: cargo fetch --locked|- name: tests|$'
summary="$(job macos-summary)"
for j in "$needed" "$summary"; do
  check "$(sed -n '1s/[ :]//gp' <<<"$j") may read, and nothing else" 0 0 \
    "$(sed -n '/^    permissions:$/,/^    [a-z-]*:$/p' <<<"$j" | sed '1d;$d' | tr '\n' '|')" '^      actions: read|      contents: read|$'
done
check "... and no job may write" 0 0 "$(grep -c '^ *[a-z-]*: write' "$CI")" '^0$'
# If one of these three lines were wrong, the answer would be empty, no Mac
# would be asked for, and every daily run would be green.
check "the answer comes from the script" 0 0 "$needed" '^        run: scripts/macos-results.sh needed$'
check "... in the step the output names" 0 0 "$needed" '^        id: ask$'
check "... as the output the Macs wait for" 0 0 "$needed" '^      run: \${{ steps.ask.outputs.run }}$'
check "a failed step fails its job" 0 0 "$(grep -c 'continue-on-error' "$CI")" '^0$'
check "a part that fails does not stop the others" 0 0 "$macos" '^      fail-fast: false$'
check "a hung test script fails the step, before the job's own limit" 0 0 \
  "$(grep -n 'timeout-minutes' <<<"$macos" | sed 's/^[0-9]*://' | tr '\n' '|')" '^    timeout-minutes: 135|        timeout-minutes: 120|$'
check "after the Macs, whatever happened, a job says what came of them" 0 0 "$summary" \
  "^    if: \${{ always() && needs.macos.result != 'skipped' }}\$"
check "... it waits for them" 0 0 "$summary" '^    needs: macos$'
check "... and asks the same script" 0 0 "$summary" '^        run: scripts/macos-results.sh summary$'
check "a scheduled run is not stopped by a later one" 0 0 "$(cat "$CI")" \
  "^  cancel-in-progress: \${{ github.event_name != 'schedule' }}\$"
check "... and the weekly and the daily ones do not wait for each other" 0 0 "$(cat "$CI")" \
  '^  group: .*-\${{ github.event.schedule }}$'

if [ "$FAILS" -ne 0 ]; then
  echo "$FAILS check(s) failed"
  exit 1
fi
echo "all checks passed"
