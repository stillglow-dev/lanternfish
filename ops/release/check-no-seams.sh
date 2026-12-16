#!/usr/bin/env bash
# Fail if a binary was built with lanternfish-index's or lanternfish-nav's
# `test-seams` feature (fault injection: SIGKILL and ENOSPC at named
# points; nav worker crash, hang and allocation hooks). Only builds with
# test targets enable it (`cargo test`, `cargo build --all-targets`: dev-
# dependency features unify under resolver 3); a shipped binary must
# never carry it. Usage: check-no-seams.sh BINARY...
set -euo pipefail
status=0
for bin in "$@"; do
  for name in LANTERNFISH_TEST_CRASH_AT LANTERNFISH_TEST_ENOSPC_AT \
    LANTERNFISH_TEST_UPDATE_PAUSE_MS LANTERNFISH_TEST_COUNT_FAULTS \
    LANTERNFISH_TEST_NAV_WORKER; do
    if LC_ALL=C grep -aq "$name" "$bin"; then
      echo "check-no-seams.sh: $bin contains $name: built with test-seams; refusing to ship it" >&2
      status=1
    fi
  done
done
exit "$status"
