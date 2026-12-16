#!/usr/bin/env bash
# Starts the stand. Refuses while benchmark processes run (latency gates share
# the host) unless --force. --no-bitbucket skips Bitbucket and its database.
#   up.sh [--force] [--no-bitbucket] [--no-wait]
set -euo pipefail
. "$(dirname "$0")/lib.sh"
FORCE=0 BB=1 WAIT=1
for a in "$@"; do case "$a" in
  --force) FORCE=1 ;; --no-bitbucket) BB=0 ;; --no-wait) WAIT=0 ;;
  *) die "unknown option $a" ;; esac; done
if procs="$(bench_running)"; then
  echo "benchmark processes are running:" >&2; echo "$procs" >&2
  [ "$FORCE" = 1 ] || die "refusing to start the stand (use --force to override)"
  echo "--force given; starting anyway" >&2
fi
"$STAND_DIR/gen-secrets.sh" >/dev/null
load_secrets
if [ "$BB" = 1 ]; then compose --profile bitbucket up -d
else compose up -d gitea gitlab gerrit; fi
[ "$WAIT" = 1 ] && "$STAND_DIR/wait-health.sh" $([ "$BB" = 1 ] || echo --no-bitbucket)
compose ps
