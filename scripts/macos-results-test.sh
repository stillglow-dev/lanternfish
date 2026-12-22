#!/usr/bin/env bash
# Tests of scripts/macos-results.sh against a stand-in gh, which answers from
# files in the shape of the API's and applies the script's own --jq filter
# (jq is needed). How ci.yml calls the script is checked in
# macos-tests-test.sh.
set -uo pipefail
export LC_ALL=C
unset BASH_ENV ENV CDPATH

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
SCRIPT="$ROOT/scripts/macos-results.sh"
TMP="$(mktemp -d)" || exit 1
[ -d "$TMP" ] || exit 1
trap 'rm -rf "$TMP"' EXIT
FAILS=0

report() { # name, good or not, text
  if [ "$2" = 1 ]; then
    echo "ok   $1"
  else
    echo "FAIL $1:"
    printf '%s\n' "$3" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  fi
}
wants() { # name, wanted exit, wanted lines of $GITHUB_OUTPUT, pattern in the output
  local good=0
  if [ "$rc" = "$2" ] && [ "$answer" = "$3" ] && grep -q -- "$4" <<<"$out"; then good=1; fi
  report "$1" "$good" "exit $rc (wanted $2), answer '$answer' (wanted '$3'), output: $out"
}

mkdir -p "$TMP/bin" "$TMP/api"
cat >"$TMP/bin/gh" <<'STUB'
#!/bin/bash
[ "$1 $2 $4" = "api --paginate --jq" ] || { echo "gh: unexpected: $*" >&2; exit 64; }
case "$3" in
  "repos/o/r/actions/workflows/ci.yml/runs?branch=main&head_sha=abc123&per_page=100") f=runs ;;
  "repos/o/r/actions/runs/"*"/jobs?filter=$ATTEMPTS&per_page=100") f="${3#repos/o/r/actions/runs/}"; f="${f%%/*}" ;;
  *) echo "gh: unexpected: $3" >&2; exit 64 ;;
esac
[ -f "$API/$f.json" ] || { echo "gh: HTTP 502" >&2; exit 1; }
exec jq -r "$5" "$API/$f.json"
STUB
chmod 755 "$TMP/bin/gh"

# The runs on the commit, the newest first, as the API has them: an id, and
# after a colon its conclusion (success if none is given), or `queued`.
runs() {
  local i list=""
  rm -f "$TMP"/api/*.json
  for i in "$@"; do
    case "$i" in
      *:queued) i="{\"id\":${i%:*},\"status\":\"queued\",\"conclusion\":null}" ;;
      *:*) i="{\"id\":${i%:*},\"status\":\"completed\",\"conclusion\":\"${i#*:}\"}" ;;
      *) i="{\"id\":$i,\"status\":\"completed\",\"conclusion\":\"success\"}" ;;
    esac
    list="$list${list:+,}$i"
  done
  echo "{\"total_count\":$#,\"workflow_runs\":[$list]}" >"$TMP/api/runs.json"
}
# A job: part, hour it ended, its conclusion, the conclusion of its step
# `tests` (none: the job has no steps, as when no Mac came).
j() {
  local steps=""
  [ -z "${4:-}" ] || steps="{\"name\":\"Set up job\",\"status\":\"completed\",\"conclusion\":\"success\"},{\"name\":\"tests\",\"status\":\"completed\",\"conclusion\":\"$4\"}"
  printf '{"name":"macos (%s)","status":"completed","conclusion":"%s","completed_at":"2026-01-02T%s:00:00Z","html_url":"https://example.invalid/%s/%s","steps":[%s]}' \
    "$1" "$3" "$2" "$2" "$1" "$steps"
}
pass() { j "$1" "$2" success success; }
fail() { j "$1" "$2" failure failure; }
no_mac() { j "$1" "$2" cancelled; }
parts="$(sed -n 's/^PARTS="\(.*\)"$/\1/p' "$ROOT/scripts/macos-tests.sh")"
each() { # function, hour, part to leave out: that job for every part
  local p s=""
  for p in $parts; do [ "$p" = "${3:-}" ] || s="$s${s:+,}$("$1" "$p" "$2")"; done
  echo "$s"
}
jobs_of() { # run id, jobs; the gate's job is there too and says nothing
  local id="$1" n IFS=,
  shift
  n="$(grep -o '"html_url"' <<<"$*" | wc -l | tr -d ' ')"
  echo "{\"total_count\":$((n + 1)),\"jobs\":[{\"name\":\"gate\",\"status\":\"completed\",\"conclusion\":\"failure\",\"completed_at\":\"2026-01-02T23:00:00Z\",\"steps\":[{\"name\":\"tests\",\"conclusion\":\"failure\"}]}${*:+,$*}]}" >"$TMP/api/$id.json"
}
call() { # mode, attempts it should ask for: sets out, rc, answer and page
  : >"$TMP/output"
  : >"$TMP/page"
  out="$(PATH="$TMP/bin:$PATH" API="$TMP/api" ATTEMPTS="$2" GITHUB_REPOSITORY=o/r GITHUB_SHA=abc123 GITHUB_RUN_ID=1 \
    GITHUB_OUTPUT="$TMP/output" GITHUB_STEP_SUMMARY="$TMP/page" /bin/bash "$SCRIPT" "$1" 2>&1)"
  rc=$?
  answer="$(cat "$TMP/output")"
  page="$(cat "$TMP/page")"
}
needed() { call needed all; }
summary() { call summary latest; }

# ---- needed
runs
needed
wants "no earlier run: the Macs are asked for" 0 run=true 'not passed yet'
runs 1
jobs_of 1 "$(each pass 01)"
needed
wants "every part passed: they are not" 0 run=false 'every part passed'
runs 2 1
jobs_of 1 "$(pass crates 01)" "$(each no_mac 01 crates)"
jobs_of 2 "$(no_mac crates 07)" "$(each pass 07 crates)"
needed
wants "... also in different runs, and a later job without a Mac changes nothing" 0 run=false .
for p in $parts; do
  runs 1
  jobs_of 1 "$(each pass 01 "$p")"
  needed
  wants "without $p they are asked for" 0 run=true "not passed yet: $p\$"
done
runs 1
jobs_of 1 "$(each no_mac 01)"
needed
wants "no Mac came: asked again" 0 run=true .
jobs_of 1 "$(j crates 01 failure)"
needed
wants "... also when GitHub calls such a job failed" 0 run=true .
jobs_of 1 "$(j crates 01 failure skipped)"
needed
wants "a Mac that never reached the tests: asked again" 0 run=true .
jobs_of 1 "$(each pass 01 daemon)" "$(fail daemon 01)"
needed
wants "a test failed: the question fails" 1 "" '^::error::.*failed.*: daemon;'
wants "... and names the job" 1 "" 'macos (daemon) https://example.invalid/01/daemon'
jobs_of 1 "$(fail daemon 01)"
needed
wants "... also when other parts have no result" 1 "" '^::error::'
runs 1
jobs_of 1 "$(j crates 01 failure timed_out)"
needed
wants "tests that ran out of time have failed" 1 "" 'macos (crates)'

# The newest result counts.
runs 2 1
jobs_of 1 "$(each fail 01)"
jobs_of 2 "$(each pass 07)"
needed
wants "failed, then passed: passed" 0 run=false .
runs 2 1
jobs_of 1 "$(pass crates 01)" "$(each no_mac 01 crates)"
jobs_of 2 "$(fail crates 07)" "$(each pass 07 crates)"
needed
wants "passed, then failed: failed" 1 "" 'example.invalid/07/crates'
runs 2 1
jobs_of 1 "$(fail crates 09)" "$(each pass 09 crates)"
jobs_of 2 "$(each pass 07)"
needed
wants "... by the time the jobs ended, not the order of the runs" 1 "" 'example.invalid/09/crates'
runs 1
jobs_of 1 "$(each pass 01)" "$(fail server 03)"
needed
wants "... and over the attempts of one run" 1 "" 'example.invalid/03/server'
runs 2 1
jobs_of 1 "$(each pass 01)"
jobs_of 2 "$(j crates 07 cancelled cancelled)"
needed
wants "passed, then stopped during the tests: asked again" 0 run=true 'not passed yet: crates$'
jobs_of 1 "$(fail crates 01)" "$(each pass 01 crates)"
needed
wants "failed, then stopped: still failed" 1 "" 'example.invalid/01/crates'
runs 1
jobs_of 1 "$(each pass 01 crates)" "$(j crates 01 failure success)"
needed
wants "a job that failed after its tests is no proof" 0 run=true 'not passed yet: crates$'
jobs_of 1 "$(each pass 01 crates)" "$(pass crates 01 | sed 's/"completed","conclusion":"success","completed_at":"[^"]*"/"in_progress","conclusion":null,"completed_at":null/')"
needed
wants "a job that still runs is no result" 0 run=true 'not passed yet: crates$'

# No answer is given on a doubt.
runs 1
needed
wants "an API that does not answer is not a pass" 1 "" 'HTTP 502'
jobs_of 1 "$(each fail 01)"
rm "$TMP/api/runs.json"
needed
wants "... nor when it does not list the runs" 1 "" 'HTTP 502'
# Run 1 passed, and what run 2 found is not all there.
partial() { # name
  needed
  wants "$1 is an error" 1 "" '^::error::.*incomplete'
}
runs 2 1
jobs_of 1 "$(each pass 01)"
: >"$TMP/api/2.json"
partial "an empty answer for a run's jobs"
echo '{"total_count":1,"jobs":[]}' >"$TMP/api/2.json"
partial "a run with fewer jobs than it counts"
echo '{"total_count":0,"jobs":[]}' >"$TMP/api/2.json"
partial "a run without jobs"
echo '{"jobs":[]}' >"$TMP/api/2.json"
partial "an answer without a count"
jobs_of 2 "$(each pass 07)"
sed 's/"total_count":2/"total_count":3/' "$TMP/api/runs.json" >"$TMP/runs" && mv "$TMP/runs" "$TMP/api/runs.json"
partial "a list with fewer runs than it counts"
: >"$TMP/api/runs.json"
partial "an empty list of runs"
printf '%s\n' '{"total_count":2,"workflow_runs":[{"id":2,"status":"completed","conclusion":"success"}]}' \
  '{"total_count":2,"workflow_runs":[{"id":1,"status":"completed","conclusion":"success"}]}' >"$TMP/api/runs.json"
needed
wants "the count is that of all pages together" 0 run=false .
# A run that waited for another one, and was perhaps cancelled then, has no
# jobs, and GitHub says so.
no_jobs='{"total_count":0,"jobs":[]}'
for how in cancelled queued; do
  runs "2:$how" 1
  jobs_of 1 "$(each pass 01)"
  echo "$no_jobs" >"$TMP/api/2.json"
  needed
  wants "a $how run without jobs changes nothing" 0 run=false .
  echo '{"total_count":1,"jobs":[]}' >"$TMP/api/2.json"
  partial "a $how run with fewer jobs than it counts"
  : >"$TMP/api/2.json"
  partial "an empty answer for a $how run"
done
runs 2:failure 1
jobs_of 1 "$(each pass 01)"
echo "$no_jobs" >"$TMP/api/2.json"
partial "a failed run without jobs"
runs 2 1
jobs_of 1 "$(each pass 01)"
echo "$no_jobs" >"$TMP/api/2.json"
sed 's/"status":"completed","conclusion":"success"/"x":0/' "$TMP/api/runs.json" >"$TMP/runs" && mv "$TMP/runs" "$TMP/api/runs.json"
partial "a run without a status and without jobs"
runs 1
jobs_of 1 "$(each pass 01 crates)" "$(j crates 01 success cancelled)"
needed
wants "a job that succeeded without its tests is no proof" 0 run=true 'not passed yet: crates$'
jobs_of 1 "$(each pass 01 | sed 's/"completed_at":"[^"]*"/"completed_at":null/')"
needed
[ "$rc" != 0 ] && [ -z "$answer" ] && good=1 || good=0
report "a result without a time is an error" "$good" "exit $rc, $answer, $out"

# ---- summary
jobs_of 1 "$(each no_mac 01)"
summary
wants "no Mac came: a warning, not an error" 0 "" "^::warning title=No Mac came::.*for: $parts\\. .*not a failed test"
report "... and a line for each part on the run's page" \
  "$([ "$(grep -c 'NOT RUN: no Mac came$' <<<"$page")" = "$(wc -w <<<"$parts" | tr -d ' ')" ] && echo 1)" "$page"
jobs_of 1 "$(pass crates 01)" "$(fail daemon 01)" "$(j server 01 failure skipped)" "$(j scripts 01 cancelled cancelled)"
summary
wants "each part in words: passed" 0 "" '^macos (crates): passed$'
wants "... failed" 0 "" '^macos (daemon): FAILED'
wants "... broken before the tests" 0 "" '^macos (server): NOT RUN: the job broke'
wants "... stopped" 0 "" '^macos (scripts): stopped during the tests'
report "... and no word of a missing Mac" "$(grep -q 'No Mac' <<<"$out" || echo 1)" "$out"
echo '{"total_count":5,"jobs":[]}' >"$TMP/api/1.json"
summary
wants "an incomplete answer is an error here too" 1 "" '^::error::.*incomplete'
rm "$TMP/api/1.json"
summary
wants "an API that does not answer is an error here too" 1 "" 'HTTP 502'
call other all
wants "another mode is refused" 2 "" usage

if [ "$FAILS" -ne 0 ]; then
  echo "$FAILS check(s) failed"
  exit 1
fi
echo "all checks passed"
