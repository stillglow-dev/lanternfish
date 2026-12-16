#!/usr/bin/env bash
# Tests that ops/quickstart/smoke.sh refuses to start, before it changes
# anything, when its compose project already has Docker objects (its
# cleanup would remove them: they may be someone's real quick start) or is
# named lanternfish-quickstart*. Docker is a fake `docker` first on PATH
# that lists made-up objects and logs every call; no real engine, network
# or HOME is used. A refusal must exit 2, name what it found, and make no
# call that removes, stops, builds or records anything.
set -euo pipefail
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
printf '%s\n' "$*" >>"$FAKE/calls"
case "$1 ${2:-}" in
  "compose version") echo "Docker Compose version v5.0.2"; exit 0 ;;
  "version "*) echo "29.0.0"; exit 0 ;;
  "image inspect") exit 1 ;;
  "ps "*) case " $* " in *" -q "*|*" -aq "*) exit 0 ;; esac; cat "$FAKE/containers"; exit 0 ;;
  "images "*) exit 0 ;;
  "volume ls") case " $* " in *" -q "*) exit 0 ;; esac; cat "$FAKE/volumes"; exit 0 ;;
  "network ls") case " $* " in *" -q "*) exit 0 ;; esac; cat "$FAKE/networks"; exit 0 ;;
  "events "*) exec sleep 30 ;;
esac
exit 0
EOF
chmod +x "$T/bin/docker"
PY="$(command -v python3)"
mkdir -p "$T/pybin" && ln -s "$PY" "$T/pybin/python3"

run_case() { # NAME PROJECT [IMAGE] ; objects in $T/NAME/{containers,volumes,networks} -> rc in $T/NAME/rc
  local d="$T/$1" rc=0
  mkdir -p "$d/home" "$d/tmp"
  touch "$d/containers" "$d/volumes" "$d/networks" "$d/calls"
  env -i PATH="$T/bin:$T/pybin:/usr/bin:/bin" HOME="$d/home" TMPDIR="$d/tmp" FAKE="$d" \
    LF_SMOKE_MIN_FREE_GB=0 LF_SMOKE_PROJECT="$2" \
    bash "$HERE/smoke.sh" --image "${3:-lanternfish/daemon:0.1.0}" >"$d/out" 2>&1 </dev/null || rc=$?
  echo "$rc" >"$d/rc"
}
expect_refused() { # NAME PATTERN
  local d="$T/$1"
  if [[ "$(cat "$d/rc")" == 2 ]] && grep -q "$2" "$d/out"; then ok "$1: refused, naming '$2'"; else bad "$1: wanted exit 2 naming '$2', got $(cat "$d/rc")"; sed 's/^/     | /' "$d/out"; fi
  if grep -nE '(^| )(rm|down|destroy|stop|prune|kill|events|build|buildx|run|up|start|create)( |$)' "$d/calls" >"$d/bad-calls"; then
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
run_case control lf-install
if [[ "$(cat "$T/control/rc")" != 2 ]] && grep -q '^events ' "$T/control/calls"; then ok "control: went past the refusal"; else bad "control: refused or stopped early (rc $(cat "$T/control/rc"))"; sed 's/^/     | /' "$T/control/out"; fi

# The control's cleanup removes networks only by the project label, never by name alone.
if grep -q '^network rm lf-install_default' "$T/control/calls"; then bad "control: the cleanup removed a network by name"; else ok "control: no network removed by name"; fi
if grep -q '^network ls -q --filter label=com.docker.compose.project=lf-install' "$T/control/calls"; then ok "control: networks listed by the project label"; else bad "control: networks not listed by the project label"; fi

echo "smoke-refusal-test.sh: $CHECKS checks, $FAILED failed"
[[ $FAILED == 0 ]]
