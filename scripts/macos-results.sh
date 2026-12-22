#!/usr/bin/env bash
# What the `macos` jobs of .github/workflows/ci.yml found, read from the
# GitHub API. Two jobs of that workflow call it; it only reads.
#   needed    for the daily runs: do the Macs have to run on this commit of
#             main? The newest result of each part counts, over all runs.
#               a part failed       exit 1, and the job is named
#               every part passed   run=false in $GITHUB_OUTPUT
#               else                run=true
#   summary   after the macos jobs: a line for each part of this run, and a
#             warning when no Mac came. Exit 0 whatever they found, since
#             those jobs say it themselves.
#
# What a job says, from its steps:
#   passed        the job succeeded, and so did its step `tests`
#   failed        the step `tests` failed or ran out of time
#   stopped       the step `tests` began, and neither is true: someone
#                 cancelled the run, or the runner was lost. No proof of a
#                 pass, so it also ends an older one, but not a failure
#   no-mac        no steps: GitHub had no Mac, and nothing was tested
#   not-reached   it broke before the step `tests`: nothing was tested
# The last two leave the result of an earlier run as it is.
#
# An answer of the API that does not hold all it counts is an error in both
# modes: what is missing could be a failure.
set -euo pipefail
export LC_ALL=C

mode="${1:-}"
case "$mode" in needed | summary) ;; *) echo "usage: macos-results.sh needed|summary" >&2; exit 2 ;; esac
api="repos/$GITHUB_REPOSITORY/actions"
parts="$(sed -n 's/^PARTS="\(.*\)"$/\1/p' "$(dirname "$0")/macos-tests.sh")"
[ -n "$parts" ] || { echo "macos-results: no PARTS in macos-tests.sh" >&2; exit 1; }

# A line for each macOS job that has ended: time, what it says, part, link.
# shellcheck disable=SC2016
filter='select((.name | startswith("macos (")) and .status == "completed")
  | ([.steps[]? | select(.name == "tests") | .conclusion] | first) as $tests
  | (if (.steps // []) == [] then "no-mac"
     elif ([.steps[] | select(.name == "tests")] == []) or $tests == "skipped" then "not-reached"
     elif $tests == "failure" or $tests == "timed_out" then "failed"
     elif $tests == "success" and .conclusion == "success" then "passed"
     else "stopped" end) as $says
  | "\(.completed_at // error("a job that ended has no time")) \($says) \(.name | ltrimstr("macos (") | rtrimstr(")")) \(.html_url)"'
# Every page gives a line "= total_count, entries on this page" as well, and
# the entries of all pages must add up to the count.
list() { # path, name of the list, filter for an entry, fewest entries
  local lines
  lines="$(gh api --paginate "$api/$1" --jq "\"= \(.total_count) \(.$2 | length)\", (.$2[] | $3)")" || return 1
  awk -v least="$4" '$1 == "=" { if (pages++ && $2 != total) bad = 1; total = $2; got += $3 }
    END { exit !(pages && !bad && total == got "" && got >= least) }' <<<"$lines" || {
    echo "::error::GitHub's answer is incomplete, so nothing is decided: $1" >&2
    return 1
  }
  sed '/^= /d' <<<"$lines"
}
jobs() { # run id, which attempts, fewest jobs
  list "runs/$1/jobs?filter=$2&per_page=100" jobs "$filter" "$3"
}

if [ "$mode" = summary ]; then
  found="$(jobs "$GITHUB_RUN_ID" latest 1)"
  no_mac=""
  for part in $parts; do
    says="$(awk -v p="$part" '$3 == p { print $2 }' <<<"$found")"
    case "$says" in
      passed) text="passed" ;;
      failed) text="FAILED: a test failed or ran out of time" ;;
      stopped) text="stopped during the tests: no result" ;;
      no-mac) text="NOT RUN: no Mac came"; no_mac+=" $part" ;;
      not-reached) text="NOT RUN: the job broke before the tests" ;;
      *) text="NOT RUN: no job of this part has ended" ;;
    esac
    echo "macos ($part): $text"
    echo "- macos ($part): $text" >>"$GITHUB_STEP_SUMMARY"
  done
  [ -z "$no_mac" ] || echo "::warning title=No Mac came::GitHub had no Mac for:$no_mac. Nothing was tested there; this is not a failed test."
  exit 0
fi

runs="$(list "workflows/ci.yml/runs?branch=main&head_sha=$GITHUB_SHA&per_page=100" workflow_runs '"\(.id) \(.status) \(.conclusion)"' 0)"
found=""
while read -r id status conclusion; do
  [ -n "$id" ] || continue # no run at all
  # A run has jobs, if only skipped ones, unless it still waits for another
  # run or was cancelled while it did.
  case "$status $conclusion" in
    "completed cancelled") fewest=0 ;;
    "completed "* | "null "*) fewest=1 ;;
    *) fewest=0 ;;
  esac
  found+="$(jobs "$id" all "$fewest")"$'\n'
done <<<"$runs"
# The API gives the newest run first, and a run can end after a later one:
# the time each job ended decides. All times are UTC in one format.
found="$(sort <<<"$found")"
failed="" missing=""
for part in $parts; do
  last="$(awk -v p="$part" '$3 != p { next }
    $2 == "passed" || $2 == "failed" || ($2 == "stopped" && says != "failed") { says = $2; url = $4 }
    END { print says, url }' <<<"$found")"
  case "$last" in
    "passed "*) ;;
    "failed "*)
      echo "failed: macos ($part) ${last#* }"
      failed+=" $part"
      ;;
    *) missing+=" $part" ;;
  esac
done
if [ -n "$failed" ]; then
  echo "::error::the macOS tests failed on $GITHUB_SHA in an earlier run:$failed; no new try"
  exit 1
elif [ -n "$missing" ]; then
  echo "not passed yet:$missing"
  echo "run=true" >>"$GITHUB_OUTPUT"
else
  echo "every part passed on $GITHUB_SHA already"
  echo "run=false" >>"$GITHUB_OUTPUT"
fi
