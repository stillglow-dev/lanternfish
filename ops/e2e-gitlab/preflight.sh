#!/usr/bin/env bash
# GL§14.4 preconditions only (disk floor after the image allowance, Docker VM
# memory). Read-only: pulls, starts and stops nothing.
. "$(dirname "$0")/lib.sh"
preflight
