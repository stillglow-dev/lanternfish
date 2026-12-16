#!/usr/bin/env bash
# Removes the lf-e2e containers, network and volumes, and the run directory.
# Images are kept. Touches nothing outside project lf-e2e.
. "$(dirname "$0")/lib.sh"
dc down -v --remove-orphans --timeout 10 >/dev/null 2>&1 || true
case "$LF_E2E_RUN" in
  */tmp/e2e/*) rm -rf "$LF_E2E_RUN" ;;
  *) die "refusing to remove unexpected run dir $LF_E2E_RUN" ;;
esac
left=$(docker ps -aq --filter "label=com.docker.compose.project=$PROJECT")
[ -z "$left" ] || die "containers of $PROJECT remain: $left"
log "down"
