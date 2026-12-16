#!/usr/bin/env bash
# Removes this project's containers, network and volumes, and the run
# directory. Images are kept. Touches nothing outside the project, and
# checks that every other container is unchanged.
. "$(dirname "$0")/lib.sh"
others() { docker ps -a --format '{{.ID}} {{.Names}} {{.State}} {{.Label "com.docker.compose.project"}}' \
  | awk -v p="$PROJECT" '$4 != p' | sort; }
before=$(others)
# compose interpolates the whole file even for `down`; the password is
# required there, so without a value `down` refused and removed nothing.
GITLAB_ROOT_PASSWORD=unused dc down -v --remove-orphans --timeout 10 >/dev/null 2>&1 || true
case "$LF_E2E_GITLAB_RUN" in
  */tmp/e2e-gitlab/lf-*) rm -rf "$LF_E2E_GITLAB_RUN" ;;
  *) die "refusing to remove unexpected run dir $LF_E2E_GITLAB_RUN" ;;
esac
left=$(docker ps -aq --filter "label=com.docker.compose.project=$PROJECT")
[ -z "$left" ] || die "containers of $PROJECT remain: $left"
vols=$(docker volume ls -q --filter "label=com.docker.compose.project=$PROJECT")
[ -z "$vols" ] || die "volumes of $PROJECT remain: $vols"
nets=$(docker network ls -q --filter "label=com.docker.compose.project=$PROJECT")
[ -z "$nets" ] || die "networks of $PROJECT remain: $nets"
[ "$before" = "$(others)" ] || die "other containers changed during down"
log "down ($PROJECT): no containers, volumes or networks left; others unchanged"
