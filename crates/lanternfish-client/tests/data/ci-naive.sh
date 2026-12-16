#!/bin/sh
# A NAIVE absence check, kept as a counter-example for tests/ci_absence.rs.
# Do not copy it: it passes when the search was not complete.
#   ci-naive.sh lfrg <lfrg args...>   fail only if lfrg found something
#   ci-naive.sh api  <query>          fail only if MatchCount > 0
form=$1; shift
case $form in
  lfrg)
    LANTERNFISH_SERVER=$LANTERNFISH_URL "${LFRG:-lfrg}" "$@" && exit 1
    exit 0 ;;
  api)
    n=$(curl -s -X POST -H "Authorization: Bearer $LANTERNFISH_TOKEN" \
      -H 'Content-Type: application/json' \
      --data "$(jq -n --arg q "$1" '{Q: $q, Opts: {MaxDocDisplayCount: 0}}')" \
      "$LANTERNFISH_URL/api/search" | jq '.Result.MatchCount // 0')
    [ "${n:-0}" -gt 0 ] && exit 1
    exit 0 ;;
esac
