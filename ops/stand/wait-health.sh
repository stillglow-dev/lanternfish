#!/usr/bin/env bash
# Waits until each host answers. GitLab takes 3-6 minutes on first boot.
#   wait-health.sh [--no-bitbucket] [timeout_s]
set -euo pipefail
. "$(dirname "$0")/lib.sh"
BB=1; [ "${1:-}" = --no-bitbucket ] && { BB=0; shift; }
T="${1:-900}"
check() { # name url grep_pattern
  local end=$((SECONDS + T))
  until curl -fsS -m 5 "$2" 2>/dev/null | grep -Ei "$3" >/dev/null; do
    [ $SECONDS -lt $end ] || die "$1 not healthy after ${T}s"
    sleep 10
  done
  log "$1 up"
}
check gitea  "$GITEA/api/healthz" pass
check gerrit "$GERRIT/config/server/version" '"'
check gitlab "$GITLAB/users/sign_in" gitlab
[ "$BB" = 1 ] && check bitbucket "$BITBUCKET/status" 'RUNNING|FIRST_RUN'
true
