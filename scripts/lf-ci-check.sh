#!/bin/sh
# CI absence checks and ratchets against a lanternfish server (operator
# guide §3.4, "CI checks: absence and ratchets"; backlog R103).
#
#   lf-ci-check.sh lfrg absent  [lfrg options] PATTERN    fail if anything matches
#   lf-ci-check.sh lfrg ratchet FILE [lfrg options] PATTERN
#                                                         fail if the count rises above FILE's
#   lf-ci-check.sh api  absent  QUERY                     the same over POST /api/search
#   lf-ci-check.sh api  ratchet QUERY FILE
#
# Exit codes, and no others:
#   0  pass: the search was complete, and nothing matched (absent) or the
#      count did not rise (ratchet);
#   1  found, or the count rose;
#   2  incomplete: something in scope was not searched (held, not yet
#      indexed, failing, stale permissions, a budget stop). Never a pass;
#   3  any other failure: usage, a missing tool, the request, an unexpected
#      exit code or HTTP status, a malformed answer, a bad ratchet file.
#
# Environment: LANTERNFISH_URL (the server) and LANTERNFISH_TOKEN (the CI
# job's token). The token's visibility is the check's scope: a repository
# the token cannot read is not searched, and nothing reports it missing.
# LFRG names the lfrg binary (default: lfrg on PATH). LF_TIMEOUT is the
# api form's request limit in seconds (default 300).
#
# The `lfrg` form searches each repository's default branch unless you pass
# --all-refs or --refs; the `api` form always searches every branch and tag.
# Needs: sh; lfrg (lfrg form) or curl and jq (api form); awk.
#
# No `set -u` or `set -e`: a shell abort exits 2, which is this script's
# "incomplete". Every input is checked instead, and every path ends in an
# explicit exit with one of the four codes.

fail() { echo "lf-ci-check: $*" >&2; exit 3; }
usage="usage: lf-ci-check.sh lfrg absent [lfrg options] PATTERN
       lf-ci-check.sh lfrg ratchet FILE [lfrg options] PATTERN
       lf-ci-check.sh api absent QUERY
       lf-ci-check.sh api ratchet QUERY FILE"

# The ratchet file: one whole number, nothing else but a final newline.
read_ratchet() {
  [ -f "$1" ] && [ -r "$1" ] || fail "cannot read ratchet file $1"
  allowed=$(cat -- "$1") || fail "cannot read ratchet file $1"
  case $allowed in
    ''|*[!0-9]*) fail "ratchet file $1 must hold one whole number" ;;
  esac
  # No leading zeros beyond a single 0, so the shell compares it as decimal.
  case $allowed in 0?*) fail "ratchet file $1 must hold one whole number" ;; esac
  # At most 18 digits, so the shell's integer tests cannot overflow.
  [ "${#allowed}" -le 18 ] || fail "ratchet file $1 holds a number with more than 18 digits"
}

# Compare `count` with the ratchet and exit; `file` names it.
# Every test is checked for an error (status 2), never read as "false".
ratchet_verdict() {
  [ "${#count}" -le 18 ] || fail "count has more than 18 digits (not a pass)"
  [ "$count" -gt "$allowed" ] 2>/dev/null
  case $? in
    0) echo "count rose: $count > $allowed (in $file)"; exit 1 ;;
    1) ;;
    *) fail "cannot compare $count with $allowed (not a pass)" ;;
  esac
  [ "$count" -lt "$allowed" ] 2>/dev/null
  case $? in
    0) echo "count fell: $count < $allowed; commit $count to $file to lock it in" ;;
    1) ;;
    *) fail "cannot compare $count with $allowed (not a pass)" ;;
  esac
  echo "ok: $count"
  exit 0
}

[ $# -ge 2 ] || fail "$usage"
form=$1 mode=$2
shift 2
case $mode in absent|ratchet) ;; *) fail "$usage" ;; esac

out=$(mktemp) || fail "mktemp failed"
trap 'rm -f "$out"' EXIT
trap 'exit 3' HUP INT TERM

case $form in
# ---- lfrg: exit 0 hit, 1 none and complete, 2 error, 3 incomplete (D95) ----
lfrg)
  if [ "$mode" = ratchet ]; then
    [ $# -ge 2 ] || fail "$usage"
    file=$1
    shift
    read_ratchet "$file"
  fi
  [ $# -ge 1 ] || fail "$usage"
  lfrg=${LFRG:-lfrg}
  command -v "$lfrg" >/dev/null 2>&1 || fail "lfrg not found ($lfrg); set LFRG"
  if [ -n "${LANTERNFISH_URL:-}" ]; then
    LANTERNFISH_SERVER=$LANTERNFISH_URL
    export LANTERNFISH_SERVER
  fi
  if [ "$mode" = absent ]; then
    "$lfrg" --color never --no-heading --why "$@" >"$out"
  else
    "$lfrg" --color never --count-by-repo --why "$@" >"$out"
  fi
  rc=$?
  # lfrg's footer and any error are already on stderr.
  case $rc in
    0) ;;
    1) [ -s "$out" ] && fail "lfrg said no match but printed rows (not a pass)" ;;
    3) echo "INCOMPLETE (not a pass): lfrg exit 3; what was not searched is listed above (lfrg --why)"
       cat -- "$out"
       exit 2 ;;
    2) fail "lfrg failed (exit 2, not a pass)" ;;
    *) fail "lfrg exit $rc (not a pass)" ;;
  esac
  if [ "$mode" = absent ]; then
    if [ "$rc" -eq 0 ]; then
      [ -s "$out" ] || fail "lfrg said it found something but printed nothing (not a pass)"
      echo "found:"
      cat -- "$out"
      exit 1
    fi
    echo "ok: 0"
    exit 0
  fi
  # --count-by-repo rows are REPO@REF:N; a `~N` (a lower bound) comes with
  # exit 3, and is refused here too.
  if [ "$rc" -eq 1 ]; then
    count=0
  else
    count=$(awk '
      { if (match($0, /:[0-9]+$/) == 0) { bad = 1; exit }
        n = substr($0, RSTART + 1); if (n !~ /^(0|[1-9][0-9]*)$/) { bad = 1; exit }
        sum += n; rows++ }
      END { if (bad || rows == 0) exit 1; printf "%d\n", sum }' "$out") \
      || fail "malformed lfrg --count-by-repo output (not a pass)"
  fi
  case $count in ''|*[!0-9]*) fail "malformed lfrg count (not a pass)" ;; esac
  ratchet_verdict ;;

# ---- api: POST /api/search in error mode; a 422 is incomplete (D41) ----
api)
  if [ "$mode" = absent ]; then
    [ $# -eq 1 ] || fail "$usage"
  else
    [ $# -eq 2 ] || fail "$usage"
  fi
  query=$1
  if [ "$mode" = ratchet ]; then
    file=$2
    read_ratchet "$file"
  fi
  command -v curl >/dev/null 2>&1 || fail "curl not found"
  command -v jq >/dev/null 2>&1 || fail "jq not found"
  [ -n "${LANTERNFISH_URL:-}" ] && [ -n "${LANTERNFISH_TOKEN:-}" ] \
    || fail "set LANTERNFISH_URL and LANTERNFISH_TOKEN"
  body=$(jq -n --arg q "$query" \
    '{Q: $q, Opts: {MaxDocDisplayCount: 0, Lanternfish: {Partial: "error"}}}') \
    || fail "jq failed"
  # The token goes in a header read from stdin, so it is not in argv.
  status=$(printf 'Authorization: Bearer %s\n' "$LANTERNFISH_TOKEN" |
    curl -sS --max-time "${LF_TIMEOUT:-300}" -o "$out" -w '%{http_code}' -X POST \
      -H @- -H 'Content-Type: application/json' \
      --data "$body" "${LANTERNFISH_URL%/}/api/search") \
    || fail "request failed (not a pass)"
  # Repository text is untrusted: control characters print as `?`.
  clean='gsub("[\u0000-\u001f\u007f-\u009f]"; "?")'
  case $status in
    200) ;;
    422) echo "INCOMPLETE (not a pass): $(jq -r ".Error? // empty | tostring | $clean" "$out" 2>/dev/null)"
         jq -r ".Lanternfish.skipped[]? | tojson | $clean" "$out" 2>/dev/null
         exit 2 ;;
    *)   fail "HTTP $status (not a pass): $(jq -r ".Error? // empty | tostring | $clean" "$out" 2>/dev/null)" ;;
  esac
  # A 200 must be the expected shape: Files an array, MatchCount a whole
  # number, both agreeing on whether anything matched, and not a disclosed
  # partial answer. In error mode the server leaves `Lanternfish` out of a
  # 200 (complete by contract); if it is there, `complete` must be literally
  # true (jq's `//` would read false as absent, so it is not used).
  count=$(jq -e '
    select((has("Lanternfish") | not) or (.Lanternfish | objects | .complete == true))
    | .Result | objects | select(.Files | type == "array")
    | select(.MatchCount | type == "number" and . >= 0 and . == floor)
    | select((.MatchCount == 0) == (.Files | length == 0)) | .MatchCount' "$out") \
    || fail "malformed or partial 200 answer (not a pass)"
  case $count in ''|*[!0-9]*) fail "malformed 200 answer (not a pass)" ;; esac
  [ "${#count}" -le 18 ] || fail "malformed 200 answer (not a pass)"
  if [ "$mode" = absent ]; then
    if [ "$count" -gt 0 ]; then
      echo "found $count matching lines:"
      jq -r ".Result.Files[] | \"\(.Repository)@\(.Branches[0] // \"?\"):\(.FileName)\" | $clean" "$out" \
        || fail "found $count matching lines, but could not list them"
      exit 1
    fi
    echo "ok: 0"
    exit 0
  fi
  ratchet_verdict ;;

*) fail "$usage" ;;
esac
