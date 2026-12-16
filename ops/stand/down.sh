#!/usr/bin/env bash
# Stops and removes the stand's containers. Named volumes (all host state) are kept;
# `docker compose -p lf-stand down -v` would delete them.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
load_secrets
compose --profile bitbucket down
