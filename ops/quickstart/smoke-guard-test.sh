#!/usr/bin/env bash
# Tests of the quick-start smoke's Docker guard, ops/quickstart/smoke_guard.py,
# on made-up snapshots and event streams. No Docker, no network.
#
# The clean case is a run like the one other projects' CI disturbed: while
# the smoke ran, another compose project started containers, volumes and a
# network, and a foreign container changed state. That is reported (NOTE)
# and passes. Each other case changes one thing and must fail: a container,
# an anonymous volume, a network or the built image of the smoke's left
# behind; an image pulled for the smoke; an object that was there before
# removed (unless another project's, with its destroy event) or a tag that
# was there before moved; no event stream.
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd -P)"
GUARD="$HERE/smoke_guard.py"
T="$(mktemp -d "${TMPDIR:-/tmp}/lf-smoke-guard-test.XXXXXX")"
trap 'rm -rf "$T"' EXIT
P=lf-install RUN=run-1234 IMAGE=lanternfish/daemon:install-smoke
TAB=$'\t'

CHECKS=0 FAILED=0
ok() { CHECKS=$((CHECKS + 1)); echo "ok   $*"; }
bad() { CHECKS=$((CHECKS + 1)); FAILED=$((FAILED + 1)); echo "FAIL $*"; }

hex() { printf '%064d' 0 | tr 0 "$1"; }
C_DB="$(hex a)" C_QS="$(hex b)" C_CI="$(hex c)" C_OURS="$(hex d)" C_RUN="$(hex e)" C_FOREIGN_RUN="$(hex f)"
ANON_OLD="$(hex 1)" ANON_OURS="$(hex 2)" ANON_FOREIGN="$(hex 3)"
N_BRIDGE="$(hex 4)" N_COMPASS="$(hex 5)" N_CI="$(hex 6)" N_OURS="$(hex 7)" N_DEV="$(hex 8)"

# A fresh case directory holding the clean run; the case then edits it.
clean_case() { # DIR
  local d="$1"
  mkdir -p "$d/before" "$d/after"
  cat >"$d/before/containers" <<EOF
$C_DB${TAB}supabase_db_compass${TAB}public.ecr.aws/supabase/postgres:17.12.0.002${TAB}running${TAB}com.docker.compose.project=compass,com.supabase.cli.project=compass
$C_QS${TAB}lanternfish-quickstart-git-1${TAB}lanternfish/daemon:0.1.0${TAB}exited${TAB}com.docker.compose.project=lanternfish-quickstart
EOF
  cat >"$d/before/images" <<EOF
sha256:$(hex 8)${TAB}lanternfish/daemon:0.1.0
sha256:$(hex 8)${TAB}lanternfish/daemon:0.1.0-amd64
sha256:$(hex 9)${TAB}public.ecr.aws/supabase/postgres:17.12.0.002
EOF
  cat >"$d/before/volumes" <<EOF
supabase_db_compass${TAB}com.supabase.cli.project=compass
$ANON_OLD${TAB}com.docker.volume.anonymous=
EOF
  cat >"$d/before/networks" <<EOF
$N_BRIDGE${TAB}bridge${TAB}
$N_COMPASS${TAB}supabase_network_compass${TAB}com.supabase.cli.project=compass
$N_DEV${TAB}devnet${TAB}
EOF
  # After: the same, the foreign database restarted, and another project's
  # CI came up (smoke3's signupday_ci), with an anonymous volume of its own.
  sed "s/${TAB}running${TAB}/${TAB}exited${TAB}/" "$d/before/containers" >"$d/after/containers"
  cat >>"$d/after/containers" <<EOF
$C_CI${TAB}supabase_db_signupday_ci${TAB}public.ecr.aws/supabase/postgres:17.11.0.006${TAB}running${TAB}com.supabase.cli.project=signupday_ci
EOF
  cp "$d/before/images" "$d/after/images"
  printf 'sha256:%s\tpublic.ecr.aws/supabase/postgres:17.11.0.006\n' "$(hex 0)" >>"$d/after/images"
  cp "$d/before/volumes" "$d/after/volumes"
  printf 'supabase_db_signupday_ci\tcom.supabase.cli.project=signupday_ci\n%s\tcom.docker.volume.anonymous=\n' "$ANON_FOREIGN" >>"$d/after/volumes"
  cp "$d/before/networks" "$d/after/networks"
  printf '%s\tsupabase_network_signupday_ci\tcom.supabase.cli.project=signupday_ci\n' "$N_CI" >>"$d/after/networks"
  # The events: the smoke's own containers (compose, and a docker run with
  # the run label) came and went, each with its volumes; the foreign CI
  # pulled an image and mounted its own anonymous volume.
  cat >"$d/events" <<EOF
{"Type":"image","Action":"tag","Actor":{"ID":"sha256:$(hex 8)","Attributes":{"name":"$IMAGE"}}}
{"Type":"network","Action":"create","Actor":{"ID":"$N_OURS","Attributes":{"name":"${P}_default","type":"bridge"}}}
{"Type":"volume","Action":"create","Actor":{"ID":"${P}_conf","Attributes":{"driver":"local"}}}
{"Type":"container","Action":"create","Actor":{"ID":"$C_OURS","Attributes":{"image":"$IMAGE","name":"$P-net-1","com.docker.compose.project":"$P"}}}
{"Type":"volume","Action":"mount","Actor":{"ID":"${P}_conf","Attributes":{"container":"$C_OURS","destination":"/etc/lanternfish"}}}
{"Type":"network","Action":"connect","Actor":{"ID":"$N_OURS","Attributes":{"container":"$C_OURS","name":"${P}_default"}}}
{"Type":"container","Action":"create","Actor":{"ID":"$C_RUN","Attributes":{"image":"$IMAGE","name":"brave_turing","lanternfish.smoke.run":"$RUN"}}}
{"Type":"volume","Action":"create","Actor":{"ID":"$ANON_OURS","Attributes":{"driver":"local"}}}
{"Type":"volume","Action":"mount","Actor":{"ID":"$ANON_OURS","Attributes":{"container":"$C_RUN","destination":"/var/lib/lanternfish"}}}
{"Type":"container","Action":"destroy","Actor":{"ID":"$C_RUN","Attributes":{"image":"$IMAGE","name":"brave_turing"}}}
{"Type":"volume","Action":"destroy","Actor":{"ID":"$ANON_OURS","Attributes":{"driver":"local"}}}
{"Type":"container","Action":"destroy","Actor":{"ID":"$C_OURS","Attributes":{"image":"$IMAGE","name":"$P-net-1"}}}
{"Type":"volume","Action":"destroy","Actor":{"ID":"${P}_conf","Attributes":{"driver":"local"}}}
{"Type":"network","Action":"destroy","Actor":{"ID":"$N_OURS","Attributes":{"name":"${P}_default","type":"bridge"}}}
{"Type":"image","Action":"untag","Actor":{"ID":"sha256:$(hex 8)","Attributes":{"name":"$IMAGE"}}}
{"Type":"image","Action":"pull","Actor":{"ID":"public.ecr.aws/supabase/postgres:17.11.0.006","Attributes":{"name":"public.ecr.aws/supabase/postgres"}}}
{"Type":"container","Action":"create","Actor":{"ID":"$C_CI","Attributes":{"image":"public.ecr.aws/supabase/postgres:17.11.0.006","name":"supabase_db_signupday_ci"}}}
{"Type":"container","Action":"create","Actor":{"ID":"$C_FOREIGN_RUN","Attributes":{"image":"alpine:3","name":"other"}}}
{"Type":"volume","Action":"mount","Actor":{"ID":"$ANON_FOREIGN","Attributes":{"container":"$C_FOREIGN_RUN","destination":"/data"}}}
EOF
}

guard() { # DIR [BUILT] -> stdout+stderr in DIR/out, exit status in DIR/rc
  local rc=0
  python3 -I "$GUARD" check --dir "$1" --project "$P" --image "$IMAGE" --built "${2:-1}" --run "$RUN" >"$1/out" 2>&1 || rc=$?
  echo "$rc" >"$1/rc"
}
expect_pass() { # NAME DIR
  if [[ "$(cat "$2/rc")" == 0 ]] && ! grep -q '^FAIL' "$2/out"; then ok "$1: passes"; else bad "$1: wanted a pass, got rc $(cat "$2/rc")"; sed 's/^/     | /' "$2/out"; fi
}
expect_fail() { # NAME DIR PATTERN
  if [[ "$(cat "$2/rc")" == 1 ]] && grep -q "^FAIL.*$3" "$2/out"; then ok "$1: fails ($3)"; else bad "$1: wanted rc 1 and a FAIL line matching '$3', got rc $(cat "$2/rc")"; sed 's/^/     | /' "$2/out"; fi
}
new_case() { local d="$T/$1"; clean_case "$d"; echo "$d"; }

# Clean: other projects' objects appeared and changed state; nothing of ours is left.
d="$(new_case clean)"; guard "$d"; expect_pass clean "$d"
for want in supabase_db_signupday_ci supabase_network_signupday_ci "$ANON_FOREIGN" 'supabase_db_compass.*running -> exited' 'pull.*postgres:17.11.0.006'; do
  if grep -q "^NOTE.*$want" "$d/out"; then ok "clean: NOTE names $want"; else bad "clean: no NOTE for $want"; sed 's/^/     | /' "$d/out"; fi
done

# A compose container of the project's left behind.
d="$(new_case leaked-container)"
printf '%s\t%s-net-1\t%s\texited\tcom.docker.compose.project=%s\n' "$C_OURS" "$P" "$IMAGE" "$P" >>"$d/after/containers"
guard "$d"; expect_fail leaked-container "$d" "container.*$P-net-1"

# A docker run of the smoke's (run label, random name) left behind.
d="$(new_case leaked-run-container)"
printf '%s\tbrave_turing\t%s\texited\tlanternfish.smoke.run=%s\n' "$C_RUN" "$IMAGE" "$RUN" >>"$d/after/containers"
guard "$d"; expect_fail leaked-run-container "$d" "container.*brave_turing"

# An anonymous volume (no label, random name) a container of the smoke's mounted, left behind.
d="$(new_case leaked-anonymous-volume)"
printf '%s\tcom.docker.volume.anonymous=\n' "$ANON_OURS" >>"$d/after/volumes"
guard "$d"; expect_fail leaked-anonymous-volume "$d" "volume.*$ANON_OURS"

# A named project volume left behind.
d="$(new_case leaked-named-volume)"
printf '%s_data\tcom.docker.compose.project=%s\n' "$P" "$P" >>"$d/after/volumes"
guard "$d"; expect_fail leaked-named-volume "$d" "volume.*${P}_data"

# The project network left behind.
d="$(new_case leaked-network)"
printf '%s\t%s_default\tcom.docker.compose.project=%s\n' "$N_OURS" "$P" "$P" >>"$d/after/networks"
guard "$d"; expect_fail leaked-network "$d" "network.*${P}_default"

# The built image left behind; with --image (not built) the same tag is not ours to remove.
d="$(new_case leaked-image)"
printf 'sha256:%s\t%s\n' "$(hex 8)" "$IMAGE" >>"$d/after/images"
guard "$d"; expect_fail leaked-image "$d" "image.*$IMAGE"
d="$(new_case given-image-kept)"
printf 'sha256:%s\t%s\n' "$(hex 8)" "$IMAGE" | tee -a "$d/before/images" >>"$d/after/images"
guard "$d" 0; expect_pass given-image-kept "$d"

# An image pulled for a container of the smoke's: the pull event, and the
# container's image absent before.
d="$(new_case pulled-image)"
printf '{"Type":"image","Action":"pull","Actor":{"ID":"alpine:3.20","Attributes":{"name":"alpine"}}}\n{"Type":"container","Action":"create","Actor":{"ID":"%s","Attributes":{"image":"alpine:3.20","name":"x","lanternfish.smoke.run":"%s"}}}\n' "$(hex 9)" "$RUN" >>"$d/events"
printf 'sha256:%s\talpine:3.20\n' "$(hex e)" >>"$d/after/images"
guard "$d"; expect_fail pulled-image "$d" "pull.*alpine:3.20"
expect_fail pulled-image-run "$d" "ran alpine:3.20, which was not here before"
# The same with no pull event (a pull that left no event): the container's image is still caught.
d="$(new_case pulled-image-no-event)"
printf '{"Type":"container","Action":"create","Actor":{"ID":"%s","Attributes":{"image":"docker.io/library/alpine:3.20","name":"x","com.docker.compose.project":"%s"}}}\n' "$(hex 9)" "$P" >>"$d/events"
guard "$d"; expect_fail pulled-image-no-event "$d" "ran docker.io/library/alpine:3.20, which was not here before"
# A pull of a lanternfish image, by anyone, while the smoke runs.
d="$(new_case pulled-lanternfish)"
printf '{"Type":"image","Action":"pull","Actor":{"ID":"lanternfish/daemon:0.1.0","Attributes":{"name":"lanternfish/daemon"}}}\n' >>"$d/events"
guard "$d"; expect_fail pulled-lanternfish "$d" "pull.*lanternfish/daemon:0.1.0"

# Objects that were there before, removed (with the destroy event a real
# removal records) or changed. Each fails on its own merits: a lanternfish
# project's container, an anonymous volume, an unlabelled network.
destroyed() { printf '{"Type":"%s","Action":"destroy","Actor":{"ID":"%s","Attributes":{}}}\n' "$2" "$3" >>"$1/events"; }
d="$(new_case removed-container)"
grep -v lanternfish-quickstart-git-1 "$d/after/containers" >"$d/x" && mv "$d/x" "$d/after/containers"
destroyed "$d" container "$C_QS"
guard "$d"; expect_fail removed-container "$d" "container.*lanternfish-quickstart-git-1.*gone"
d="$(new_case removed-volume)"
grep -v "^$ANON_OLD" "$d/after/volumes" >"$d/x" && mv "$d/x" "$d/after/volumes"
destroyed "$d" volume "$ANON_OLD"
guard "$d"; expect_fail removed-volume "$d" "volume.*$ANON_OLD.*gone"
d="$(new_case removed-network)"
grep -v devnet "$d/after/networks" >"$d/x" && mv "$d/x" "$d/after/networks"
destroyed "$d" network "$N_DEV"
guard "$d"; expect_fail removed-network "$d" "network devnet.*gone"
# Another project's labelled network gone with no destroy event: not known to be its owner's doing.
d="$(new_case removed-foreign-no-event)"
grep -v supabase_network_compass "$d/after/networks" >"$d/x" && mv "$d/x" "$d/after/networks"
guard "$d"; expect_fail removed-foreign-no-event "$d" "network supabase_network_compass.*gone"
# Another project's CI tearing its stack down during the run (as in a real
# run: containers with a compose label, volumes and a network with only the
# supabase label, each with its destroy event): NOTE, not a failure.
d="$(new_case foreign-teardown)"
for n in auth db; do
  id="$(hex "$([[ $n == db ]] && echo 9 || echo 8)")"
  printf '%s\tsupabase_%s_signupday_ci\tpublic.ecr.aws/supabase/x:1\trunning\tcom.docker.compose.project=signupday_ci,com.supabase.cli.project=signupday_ci\n' "$id" "$n" >>"$d/before/containers"
  destroyed "$d" container "$id"
done
for v in supabase_db_signupday_ci supabase_storage_signupday_ci; do
  printf '%s\tcom.supabase.cli.project=signupday_ci\n' "$v" >>"$d/before/volumes"
  grep -v "^$v" "$d/after/volumes" >"$d/x" && mv "$d/x" "$d/after/volumes"
  destroyed "$d" volume "$v"
done
grep -v supabase_network_signupday_ci "$d/after/networks" >"$d/x" && mv "$d/x" "$d/after/networks"
printf '%s\tsupabase_network_signupday_ci\tcom.supabase.cli.project=signupday_ci\n' "$N_CI" >>"$d/before/networks"
destroyed "$d" network "$N_CI"
grep -v supabase_db_signupday_ci "$d/after/containers" >"$d/x" && mv "$d/x" "$d/after/containers"
guard "$d"; expect_pass foreign-teardown "$d"
if [[ "$(grep -c '^NOTE.*project signupday_ci, not ours.*removed' "$d/out")" == 5 ]]; then ok "foreign-teardown: 5 removals noted"; else bad "foreign-teardown: removals not noted"; sed 's/^/     | /' "$d/out"; fi
d="$(new_case untagged-image)"
grep -v '0.1.0-amd64' "$d/after/images" >"$d/x" && mv "$d/x" "$d/after/images"
guard "$d"; expect_fail untagged-image "$d" "tag lanternfish/daemon:0.1.0-amd64.*gone"
d="$(new_case moved-tag)"
sed "s|^sha256:$(hex 9)|sha256:$(hex 6)|" "$d/after/images" >"$d/x" && mv "$d/x" "$d/after/images"
guard "$d"; expect_fail moved-tag "$d" "tag public.ecr.aws/supabase/postgres:17.12.0.002.*moved"

# A project object left over from an earlier run is not "removed" when the smoke clears it.
# Anything of the project's already there before the run fails: the cleanup
# would remove it, and it may be someone's real data (smoke.sh refuses to
# start in that case; this is the guard's own check).
d="$(new_case earlier-leftover)"
printf '%s_conf\tcom.docker.compose.project=%s\n' "$P" "$P" >>"$d/before/volumes"
guard "$d"; expect_fail earlier-leftover "$d" "before the run.*volume ${P}_conf"
d="$(new_case earlier-container)"
printf '%s\t%s-net-1\tlanternfish/daemon:0.1.0\texited\tcom.docker.compose.project=%s\n' "$(hex 9)" "$P" "$P" >>"$d/before/containers"
guard "$d"; expect_fail earlier-container "$d" "before the run.*container $P-net-1"

# Each way of telling the smoke's own objects apart, on its own.
# A volume and a network matched only by the project label (not named for it).
d="$(new_case label-only-volume)"
printf 'custom-vol\tcom.docker.compose.project=%s\n' "$P" >>"$d/after/volumes"
guard "$d"; expect_fail label-only-volume "$d" "volume custom-vol"
d="$(new_case label-only-network)"
printf '%s\tcustom-net\tcom.docker.compose.project=%s\n' "$(hex 9)" "$P" >>"$d/after/networks"
guard "$d"; expect_fail label-only-network "$d" "network custom-net"
# A container known to be ours only from its create event (its listed labels lost).
d="$(new_case event-only-container)"
printf '%s\tbrave_turing\talpine:3\texited\t\n' "$C_RUN" >>"$d/after/containers"
guard "$d"; expect_fail event-only-container "$d" "container brave_turing"
# A container of the built image, with no label, no project name and no event.
d="$(new_case built-image-container)"
printf '%s\tquirky_hopper\t%s\texited\t\n' "$(hex 9)" "$IMAGE" >>"$d/after/containers"
guard "$d"; expect_fail built-image-container "$d" "container quirky_hopper"
# An untagged image that was there before, gone.
d="$(new_case image-id-gone)"
printf 'sha256:%s\t<none>:<none>\n' "$(hex 7)" >>"$d/before/images"
guard "$d"; expect_fail image-id-gone "$d" "image sha256:7777.*gone"

# Fail closed: no event stream, an event stream that recorded nothing, a missing snapshot.
d="$(new_case no-events)"; rm "$d/events"; guard "$d"; expect_fail no-events "$d" "event"
d="$(new_case empty-events)"; : >"$d/events"
rc=0; python3 -I "$GUARD" check --dir "$d" --project "$P" --image "$IMAGE" --built 1 --run "$RUN" --min-ours 1 >"$d/out" 2>&1 || rc=$?; echo "$rc" >"$d/rc"
expect_fail empty-events "$d" "recorded 0 containers"
# A failed run that started containers passes --min-ours 1 too.
d="$(new_case empty-events-failed-run)"; : >"$d/events"
rc=0; python3 -I "$GUARD" check --dir "$d" --project "$P" --image "$IMAGE" --built 1 --run "$RUN" --min-ours 1 >"$d/out" 2>&1 || rc=$?; echo "$rc" >"$d/rc"
expect_fail empty-events-failed-run "$d" "recorded 0 containers"
d="$(new_case min-ours-met)"
rc=0; python3 -I "$GUARD" check --dir "$d" --project "$P" --image "$IMAGE" --built 1 --run "$RUN" --min-ours 1 >"$d/out" 2>&1 || rc=$?; echo "$rc" >"$d/rc"
expect_pass min-ours-met "$d"
d="$(new_case no-after)"; rm "$d/after/networks"; guard "$d"; expect_fail no-after "$d" "snapshot"

# our-volumes: the anonymous volumes the smoke's containers mounted, for the
# mid-run checks (after down, after destroy); project-named ones excluded.
d="$(new_case our-volumes)"
got="$(python3 -I "$GUARD" our-volumes --dir "$d" --project "$P" --image "$IMAGE" --built 1 --run "$RUN")"
[[ "$got" == "$ANON_OURS" ]] && ok "our-volumes: the run's anonymous volume only" || bad "our-volumes: got '$got'"

echo "smoke-guard-test.sh: $CHECKS checks, $FAILED failed"
[[ $FAILED == 0 ]]
