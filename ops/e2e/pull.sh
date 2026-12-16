#!/usr/bin/env bash
# Pulls the pinned images (run once by the operator; tests never pull).
. "$(dirname "$0")/lib.sh"
for img in $(dc config --images); do docker pull -q "$img"; done
