#!/usr/bin/env bash
# Pulls the pinned images, after the preconditions (tests never pull).
. "$(dirname "$0")/lib.sh"
preflight || die "preconditions failed; nothing pulled"
for img in $(GITLAB_ROOT_PASSWORD=unused dc config --images); do docker pull -q "$img"; done
