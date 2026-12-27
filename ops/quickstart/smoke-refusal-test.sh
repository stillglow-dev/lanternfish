#!/usr/bin/env bash
# Tests that ops/quickstart/smoke.sh refuses to start, before it changes
# anything, when its compose project already has Docker objects (its
# cleanup would remove them: they may be someone's real quick start) or is
# named lanternfish-quickstart*. Docker is a fake `docker` first on PATH
# that lists made-up objects and logs every call; no real engine, network
# or HOME is used. A refusal must exit 2, name what it found, and make no
# call that removes, stops, builds or records anything.
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd -P)"
T="$(mktemp -d "${TMPDIR:-/tmp}/lf-smoke-refusal-test.XXXXXX")"
trap 'rm -rf "$T"' EXIT
TAB=$'\t'
CHECKS=0 FAILED=0
ok() { CHECKS=$((CHECKS + 1)); echo "ok   $*"; }
bad() { CHECKS=$((CHECKS + 1)); FAILED=$((FAILED + 1)); echo "FAIL $*"; }

mkdir -p "$T/bin"
cat >"$T/bin/docker" <<'EOF'
#!/bin/bash
# Fake docker: lists $FAKE/{containers,volumes,networks}; logs every call.
# $FAKE/ps-fail-from N: the Nth container listing and later ones fail;
# $FAKE/image: the image is present; $FAKE/project-{containers,volumes,
# networks} and $FAKE/run-containers: the ids a listing by the project's
# label, or by the run's, gives.
printf '%s\n' "$*" >>"$FAKE/calls"
case "$1 ${2:-}" in
  "compose version") echo "Docker Compose version v5.0.2"; exit 0 ;;
  "version "*) echo "29.0.0"; exit 0 ;;
  "image inspect") [[ -e "$FAKE/image" ]]; exit ;;
  "ps "*)
    case " $* " in
      *" -aq --filter label=com.docker.compose.project="*) cat "$FAKE/project-containers" 2>/dev/null; exit 0 ;;
      *" -aq --filter label=lanternfish.smoke.run="*) cat "$FAKE/run-containers" 2>/dev/null; exit 0 ;;
      *" -q "*|*" -aq "*) exit 0 ;;
    esac
    echo x >>"$FAKE/ps-count"
    if [[ -s "$FAKE/ps-fail-from" ]] && (($(wc -l <"$FAKE/ps-count") >= $(cat "$FAKE/ps-fail-from"))); then
      echo "Cannot connect to the Docker daemon" >&2; exit 1
    fi
    cat "$FAKE/containers"; exit 0 ;;
  "images "*) exit 0 ;;
  "volume ls")
    case " $* " in
      *" -q --filter label=com.docker.compose.project="*) cat "$FAKE/project-volumes" 2>/dev/null; exit 0 ;;
      *" -q "*) exit 0 ;;
    esac
    cat "$FAKE/volumes"; exit 0 ;;
  "network ls")
    case " $* " in
      *" -q --filter label=com.docker.compose.project="*) cat "$FAKE/project-networks" 2>/dev/null; exit 0 ;;
      *" -q "*) exit 0 ;;
    esac
    cat "$FAKE/networks"; exit 0 ;;
  "events "*) exec sleep 30 ;;
esac
exit 0
EOF
chmod +x "$T/bin/docker"
# xargs as GNU's: it runs its command once even when it read nothing (the
# BSD one does not), so that every system tests what Linux does.
cat >"$T/bin/xargs" <<'EOF'
#!/bin/bash
args=()
while read -r line; do for a in $line; do args+=("$a"); done; done
exec "$@" ${args[@]+"${args[@]}"}
EOF
chmod +x "$T/bin/xargs"
PY="$(command -v python3)"
# python3 logs how the guard is run, then runs it.
mkdir -p "$T/pybin"
printf '#!/bin/bash\nprintf "%%s\\n" "$*" >>"$FAKE/python"\nexec %q "$@"\n' "$PY" >"$T/pybin/python3"
chmod +x "$T/pybin/python3"
# A git that fails: the smoke's first step after it starts containers
# (the fixtures) stops there.
mkdir -p "$T/gitfail" && printf '#!/bin/sh\nexit 1\n' >"$T/gitfail/git" && chmod +x "$T/gitfail/git"
# A call that removes, stops, pauses, builds, pulls, names, loads,
# connects, runs or copies anything in a container, or records anything
# (everything but a listing or a check).
CHANGING='(^| )(rm|rmi|down|destroy|stop|restart|prune|kill|events|build|buildx|run|exec|cp|rename|update|pause|unpause|up|start|create|pull|push|tag|load|import|commit|connect|disconnect)( |$)'
for c in 'rm -f x' 'rmi x' 'image rm x' 'pull debian' 'tag a b' 'restart c' 'load -i f' 'network disconnect n c' \
  'network connect n c' 'compose -p p down' 'events --since 1' 'buildx build .'; do
  if grep -qE "$CHANGING" <<<"$c"; then ok "a changing call is flagged: $c"; else bad "a changing call is not flagged: $c"; fi
done
for c in 'exec c sh' 'cp f c:/f' 'container cp f c:/f' 'rename a b' 'update --memory 1g c' 'pause c' 'unpause c'; do
  if grep -qE "$CHANGING" <<<"$c"; then ok "a changing call is flagged: $c"; else bad "a changing call is not flagged: $c"; fi
done
for c in 'ps -a --no-trunc --format {{.ID}}' 'images --no-trunc --format {{.ID}}\t{{.Repository}}:{{.Tag}}' \
  'volume ls --format {{.Name}}' 'network ls -q --filter label=x' 'image inspect x' 'compose version' 'version --format {{.Server.Version}}'; do
  if grep -qE "$CHANGING" <<<"$c"; then bad "a listing is flagged as changing: $c"; else ok "a listing is not flagged: $c"; fi
done

run_case() { # NAME PROJECT [IMAGE] ; objects in $T/NAME/{containers,volumes,networks} -> rc in $T/NAME/rc
  local d="$T/$1" rc=0 pre=""
  mkdir -p "$d/home" "$d/tmp"
  touch "$d/containers" "$d/volumes" "$d/networks" "$d/calls" "$d/python"
  [[ ! -e "$d/gitfail" ]] || pre="$T/gitfail:"
  env -i PATH="$pre$T/bin:$T/pybin:/usr/bin:/bin" HOME="$d/home" TMPDIR="$d/tmp" FAKE="$d" \
    LF_SMOKE_MIN_FREE_GB=0 LF_SMOKE_PROJECT="$2" \
    bash "$HERE/smoke.sh" --image "${3:-lanternfish/daemon:0.1.0}" >"$d/out" 2>&1 </dev/null || rc=$?
  echo "$rc" >"$d/rc"
}
expect_refused() { # NAME PATTERN
  local d="$T/$1"
  if [[ "$(cat "$d/rc")" == 2 ]] && grep -q "$2" "$d/out"; then ok "$1: refused, naming '$2'"; else bad "$1: wanted exit 2 naming '$2', got $(cat "$d/rc")"; sed 's/^/     | /' "$d/out"; fi
  if grep -nE "$CHANGING" "$d/calls" >"$d/bad-calls"; then
    bad "$1: a refusal made a changing call:"; sed 's/^/     | /' "$d/bad-calls"
  else
    ok "$1: no rm, down, destroy, build, run or events call ($(wc -l <"$d/calls" | tr -d ' ') calls, all listings)"
  fi
}
new() { mkdir -p "$T/$1"; }

# The quick start's own project name, with nothing on the engine.
new qs-name; run_case qs-name lanternfish-quickstart; expect_refused qs-name "lanternfish-quickstart"
new qs-name-suffix; run_case qs-name-suffix lanternfish-quickstart2; expect_refused qs-name-suffix "lanternfish-quickstart"

# The project already has objects: by label only, by name only, of each kind.
new vol-label; printf 'data\tcom.docker.compose.project=lf-install\n' >"$T/vol-label/volumes"
run_case vol-label lf-install; expect_refused vol-label "volume data"
new vol-name; printf 'lf-install_data\t\n' >"$T/vol-name/volumes"
run_case vol-name lf-install; expect_refused vol-name "volume lf-install_data"
new ctr-name; printf '%s\tlf-install-git-1\tlanternfish/daemon:0.1.0\texited\t\n' "$(printf '%064d' 1)" >"$T/ctr-name/containers"
run_case ctr-name lf-install; expect_refused ctr-name "container lf-install-git-1"
new net-label; printf '%s\tsomenet\tcom.docker.compose.project=lf-install\n' "$(printf '%064d' 2)" >"$T/net-label/networks"
run_case net-label lf-install; expect_refused net-label "network somenet"

# Control: no objects of the project's (another project's are fine): the
# smoke goes past the refusal (it starts the event stream), so the refusal
# is not a blanket one. It then fails, as the fake has no image.
new control; printf '%s\tother-git-1\tx:1\trunning\tcom.docker.compose.project=other\n' "$(printf '%064d' 3)" >"$T/control/containers"
two() { printf '%064d\n%064d\n' "$1" "$2"; }
two 9 10 >"$T/control/project-networks"
two 11 12 >"$T/control/project-containers"
two 13 14 >"$T/control/run-containers"
printf 'lf-install_a\nlf-install_b\n' >"$T/control/project-volumes"
run_case control lf-install
if [[ "$(cat "$T/control/rc")" != 2 ]] && grep -q '^events ' "$T/control/calls"; then ok "control: went past the refusal"; else bad "control: refused or stopped early (rc $(cat "$T/control/rc"))"; sed 's/^/     | /' "$T/control/out"; fi

# The control's cleanup removes networks only by the project label, never by name alone.
if grep -q '^network rm lf-install_default' "$T/control/calls"; then bad "control: the cleanup removed a network by name"; else ok "control: no network removed by name"; fi
if grep -q '^network ls -q --filter label=com.docker.compose.project=lf-install' "$T/control/calls"; then ok "control: networks listed by the project label"; else bad "control: networks not listed by the project label"; fi
removed() { # WHAT CALL
  if grep -qxF "$2" "$T/control/calls"; then ok "control: $1 are all removed"; else bad "control: $1 were not all removed"; fi
}
removed "the project's networks, listed by its label," "network rm $(two 9 10 | paste -s -d ' ' -)"
removed "the project's containers" "rm -f -v $(two 11 12 | paste -s -d ' ' -)"
removed "the run's containers" "rm -f -v $(two 13 14 | paste -s -d ' ' -)"
removed "the project's volumes" "volume rm lf-install_a lf-install_b"
# The guard's check gets --min-ours 0: no container was started.
if grep -q 'smoke_guard.py check .* --min-ours 0$' "$T/control/python"; then ok "control: stopped before starting containers, the guard's check gets --min-ours 0"; else bad "control: the guard's check did not get --min-ours 0"; sed 's/^/     | /' "$T/control/python"; fi

# Started: the image is there, so containers may start (here the fixtures
# step fails first): the guard's check gets --min-ours 1, so an event
# stream that saw none of ours fails the run.
new started; touch "$T/started/image" "$T/started/gitfail"
run_case started lf-install
if grep -q 'smoke_guard.py check .* --min-ours 1$' "$T/started/python"; then ok "started: the guard's check gets --min-ours 1"; else bad "started: the guard's check did not get --min-ours 1"; sed 's/^/     | /' "$T/started/python"; fi
if [[ "$(cat "$T/started/rc")" == 1 ]] && grep -q 'GUARD\|FAIL' "$T/started/out"; then ok "started: the run fails"; else bad "started: wanted exit 1, got $(cat "$T/started/rc")"; sed 's/^/     | /' "$T/started/out"; fi
# Its cleanup listed nothing, so it asks docker to remove nothing.
if grep -q '^network ls -q --filter label=com.docker.compose.project=lf-install' "$T/started/calls" &&
  ! grep -qE '^(rm -f -v|volume rm|network rm) *$' "$T/started/calls"; then ok "started: an empty listing leads to no removal call"; else bad "started: a removal call with nothing to remove, or no listing"; fi

# A listing that fails: before anything changes, the smoke stops (exit 1),
# and once the guard has started, its before-snapshot failing stops it too.
expect_stopped() { # NAME PATTERN
  local d="$T/$1"
  if [[ "$(cat "$d/rc")" == 1 ]] && grep -q "$2" "$d/out"; then ok "$1: stopped (exit 1), naming '$2'"; else bad "$1: wanted exit 1 naming '$2', got $(cat "$d/rc")"; sed 's/^/     | /' "$d/out"; fi
}
new snap-pre; echo 1 >"$T/snap-pre/ps-fail-from"
run_case snap-pre lf-install
expect_stopped snap-pre "smoke.sh: could not list the Docker objects"
if grep -qE "$CHANGING" "$T/snap-pre/calls"; then bad "snap-pre: a changing call was made"; sed 's/^/     | /' "$T/snap-pre/calls"; else ok "snap-pre: no changing call"; fi
new snap-before; echo 2 >"$T/snap-before/ps-fail-from"
run_case snap-before lf-install
expect_stopped snap-before "GUARD: could not list the Docker objects"
# The changing calls of CALLS beyond the event stream the guard reads and
# the cleanup's own compose down (quickstart.sh destroy). On a host with an
# IPv6 loopback that names compose.v6.yaml too.
DOWN="compose -p lf-install --profile tools -f $HERE/compose.yaml"
beyond_cleanup() {
  grep -E "$CHANGING" "$1" | grep -vE '^events --since [0-9]+ --format [^;&|]*$' |
    grep -vxF -e "$DOWN down --volumes --remove-orphans" \
      -e "$DOWN -f $HERE/compose.v6.yaml down --volumes --remove-orphans"
}
for c in 'compose -p lf-install up -d' 'compose -p lf-install run --rm git' 'compose -p lf-install --profile tools -f /elsewhere/compose.yaml down --volumes --remove-orphans' \
  "$DOWN down --volumes --remove-orphans --rmi all" "$DOWN -f /elsewhere/compose.v6.yaml down --volumes --remove-orphans" \
  "$DOWN -f $HERE/compose.v6.yaml down --volumes --remove-orphans --rmi all" 'events x; rm -f c' 'volume rm v'; do
  printf '%s\n' "$c" >"$T/sample"
  if beyond_cleanup "$T/sample" >/dev/null; then ok "beyond the cleanup: $c"; else bad "taken for the cleanup: $c"; fi
done
for c in "$DOWN down --volumes --remove-orphans" "$DOWN -f $HERE/compose.v6.yaml down --volumes --remove-orphans" \
  'events --since 1797438714 --format {{json .}} --filter type=container'; do
  printf '%s\n' "$c" >"$T/sample"
  if beyond_cleanup "$T/sample" >/dev/null; then bad "the cleanup taken for more: $c"; else ok "the cleanup: $c"; fi
done
if beyond_cleanup "$T/snap-before/calls" >/dev/null; then
  bad "snap-before: a changing call beyond the event stream and the cleanup"; sed 's/^/     | /' "$T/snap-before/calls"
else ok "snap-before: nothing changed beyond the event stream and the cleanup"; fi

echo "smoke-refusal-test.sh: $CHECKS checks, $FAILED failed"
[[ $FAILED == 0 ]]
