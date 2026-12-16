#!/usr/bin/env bash
# Tests ops/quickstart/quickstart.sh as a whole, with a fake `docker`
# first on PATH that logs every call and answers like an engine holding
# the quick start's image, volumes and containers. No real engine,
# network, HOME or image is used; lfrg is a stub that records its name.
# Run: bash ops/quickstart/quickstart-test.sh (exit 0 when every check
# passes). BASH=/bin/bash runs the script under another bash (macOS 3.2).
set -euo pipefail
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd -P)"
QS="$HERE/quickstart.sh"
RUNBASH="${BASH_UNDER_TEST:-bash}"
T="$(mktemp -d "${TMPDIR:-/tmp}/lf-quickstart-test.XXXXXX")"
T="$(cd "$T" && pwd -P)"
trap 'rm -rf "$T"' EXIT
CHECKS=0 FAILED=0
ok() { CHECKS=$((CHECKS + 1)); echo "ok   $*"; }
bad() { CHECKS=$((CHECKS + 1)); FAILED=$((FAILED + 1)); echo "FAIL $*"; }
check() { # check NAME COND-RC [detail]
  if [[ "$2" == 0 ]]; then ok "$1"; else bad "$1${3:+: $3}"; fi
}
TOKEN=abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQ
PIN1="sha256/$(printf '%064d' 1)"

mkdir "$T/bin"
cat >"$T/bin/docker" <<'EOF'
#!/bin/bash
# Fake docker. State in $FAKE: image (the image is loaded), label (the
# quick-start TLS label's value), conf (the conf volume exists), container
# (the daemon's container exists), running, cert (init prints
# "certificate: <cert>"), v6refuse (a publish on [::1] fails), held (the
# port is held: compose up fails as Docker does). Every call is logged to
# $FAKE/calls, one line each.
printf '%s\n' "$*" >>"$FAKE/calls"
if [[ "${1:-}" == compose ]]; then
  shift
  files=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      -p|--profile) shift 2 ;;
      -f) files="$files $2"; shift 2 ;;
      *) break ;;
    esac
  done
  case "${1:-}" in
    version) [[ "${2:-}" == --short ]] && echo "2.40.3" || echo "Docker Compose version v2.40.3"; exit 0 ;;
    run)
      [[ "${2:-}" == --help ]] && { echo "  --pull string"; exit 0; }
      while [[ $# -gt 0 && "$1" != scan && "$1" != init && "$1" != check && "$1" != token && "$1" != preflight ]]; do shift; done
      case "${1:-}" in
        preflight) printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/x 999999999 1 999999999 1%% /var/lib/lanternfish\n'; exit 0 ;;
        scan) echo '{"repos":[]}'; exit 0 ;;
        check) echo "config ok"; exit 0 ;;
        token)
          if [[ "${3:-}" == fingerprint ]]; then echo "$(cat "$FAKE/pin" 2>/dev/null || echo none)"; exit 0; fi
          echo "$(cat "$FAKE/token")"; exit 0 ;;
        init)
          : >"$FAKE/conf"
          if [[ " $* " == *" --team "* ]]; then
            cat >/dev/null
            echo "configured: team evaluation; hosts: gitlab; trial ends 2027-01-01; certificate: new $(cat "$FAKE/pin")"
            exit 0
          fi
          [[ " $* " != *" --rotate-token "* && ! -e "$FAKE/newtoken" ]] || { cat "$FAKE/token2" >"$FAKE/token" 2>/dev/null || true; }
          if [[ -e "$FAKE/old-init" ]]; then
            echo "configured: 1 repositories (0 local, 1 by URL); skipped: 0; sign-in token: kept"
          else
            echo "configured: 1 repositories (0 local, 1 by URL); skipped: 0; sign-in token: new; certificate: $(cat "$FAKE/cert" 2>/dev/null || echo new) $(cat "$FAKE/pin")"
          fi
          exit 0 ;;
      esac
      exit 0 ;;
    up)
      if [[ -e "$FAKE/held" ]]; then
        echo "Error response from daemon: ports are not available: exposing port TCP $(cat "$FAKE/held") -> 127.0.0.1:0: listen tcp4 $(cat "$FAKE/held"): bind: address already in use" >&2
        exit 1
      fi
      if [[ -e "$FAKE/v6refuse" && "$files" == *compose.v6.yaml* ]]; then
        echo "Error response from daemon: failed to set up container networking: driver failed programming external connectivity: Error starting userland proxy: listen tcp6 [::1]:8765: socket: address family not supported by protocol" >&2
        exit 1
      fi
      : >"$FAKE/container"; : >"$FAKE/running"; exit 0 ;;
    ps) [[ -e "$FAKE/container" ]] && echo c0ffee; exit 0 ;;
    stop) rm -f "$FAKE/running"; exit 0 ;;
    restart|down|logs|exec) exit 0 ;;
    port) [[ -e "$FAKE/running" ]] && cat "$FAKE/port" 2>/dev/null; exit 0 ;;
  esac
  exit 0
fi
case "${1:-} ${2:-}" in
  "version --format") echo "29.0.0"; exit 0 ;;
  "info --format")
    case "$3" in
      *OperatingSystem*) echo "Docker Desktop" ;;
      *Architecture*) echo "aarch64" ;;
    esac
    exit 0 ;;
  "image inspect")
    [[ -e "$FAKE/image" ]] || { echo "Error response from daemon: No such image: ${!#}" >&2; exit 1; }
    if [[ -e "$FAKE/inspect-fails" && "$*" == *quickstart-tls* ]]; then echo "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?" >&2; exit 1; fi
    case "$*" in
      *quickstart-tls*) [[ ! -e "$FAKE/label" ]] || printf '"%s"' "$(cat "$FAKE/label")"; echo ;;
      *revision*) echo "$(printf '%040d' 7)" ;;
      *) echo "sha256:$(printf '%064d' 3)" ;;
    esac
    exit 0 ;;
  "image ls") exit 0 ;;
  "volume inspect") [[ "$3" == *_conf && -e "$FAKE/conf" ]] || [[ "$3" == *_data && -e "$FAKE/conf" ]]; exit ;;
  "inspect -f")
    case "$3" in
      *Running*) [[ -e "$FAKE/running" ]] && echo true || echo false ;;
      *StartedAt*) echo "2026-12-16T00:00:00Z" ;;
    esac
    exit 0 ;;
  "logs --since")
    echo '{"event":"listening","listener":"query","generation":1}'
    echo '{"event":"startup_indexed","configured":1,"unserved":0,"refs":2,"generation":1,"stale":0}'
    exit 0 ;;
esac
exit 0
EOF
chmod 0755 "$T/bin/docker"

# new NAME: a fresh case directory with its own HOME, state and fake.
new() {
  local d="$T/$1"
  mkdir -p "$d/home" "$d/fake" "$d/state"
  printf '%s\n' "$TOKEN" >"$d/fake/token"
  printf '%s\n' "$PIN1" >"$d/fake/pin"
  printf '127.0.0.1:47765\n' >"$d/fake/port"
  : >"$d/fake/image"
  printf '1' >"$d/fake/label"
  printf '%s' "$d"
}

# run DIR ARGS...: the script under the fake, output in DIR/out, rc in DIR/rc.
run() {
  local d="$1"
  shift
  env -i PATH="$T/bin:/usr/bin:/bin" HOME="$d/home" FAKE="$d/fake" TMPDIR="$T" \
    LF_STATE_DIR="$d/state" LF_WAIT_S=5 LF_PROJECT="${PROJ:-qs-test}" \
    ${EXTRA_ENV[@]+"${EXTRA_ENV[@]}"} \
    "$RUNBASH" "$QS" "$@" >"$d/out" 2>&1 </dev/null
  echo $? >"$d/rc"
}

# The fake's call log with this checkout's path written as HERE.
calls() { sed "s#$HERE#HERE#g" "$1/fake/calls"; }

# The script's output with this run's paths written as QS and T.
norm() { sed -e "s#$QS#QS#g" -e "s#$T#T#g" "$@"; }
has() { grep -qF -- "$2" "$1"; }
calls_has() { grep -qE -- "$2" "$1/fake/calls"; }

# A kept solo state made by this script's up (a certificate in init.out).
solo_state() {
  local d="$1"
  mkdir -p "$d/state/${PROJ:-qs-test}"
  cat >"$d/state/${PROJ:-qs-test}/args" <<EOT
image=lanternfish/daemon:9.9.9
port=47765
repos=
uid=
gid=
memory=4g
disk_floor_gb=5
url=https://example.invalid/r.git
team=0
name=
publish=
gitlab=
bbc_workspace=
EOT
  printf 'configured: 1 repositories (0 local, 1 by URL); skipped: 0; sign-in token: new; certificate: new %s\n' "$PIN1" \
    >"$d/state/${PROJ:-qs-test}/init.out"
  : >"$d/fake/conf"; : >"$d/fake/container"
}

# The checks below test exit codes themselves.
set +e

# ---------------------------------------------------------------- team

# A kept team state: start, stop and status make exactly the calls and
# print exactly what they did before the solo quick start served TLS (the
# expected text is what the script at 7333dcc gave for the same state):
# no image label is read, no init runs, no compose.v6.yaml, no lfrg file.
d="$(new team)"
mkdir -p "$d/state/qs-test"
cat >"$d/state/qs-test/args" <<'EOT'
image=lanternfish/daemon:9.9.9
port=47443
repos=
uid=
gid=
memory=4g
disk_floor_gb=5
team=1
name=search.example
publish=127.0.0.1
gitlab=https://gitlab.example
bbc_workspace=
EOT
printf 'configured: team evaluation; hosts: gitlab; trial ends 2027-01-01; certificate: kept %s\n' "$PIN1" >"$d/state/qs-test/init.out"
: >"$d/fake/conf"; : >"$d/fake/container"
rm -f "$d/fake/label"
run "$d" start; norm "$d/out" >"$T/team.out"; echo "rc $(cat "$d/rc")" >>"$T/team.out"
run "$d" stop; norm "$d/out" >>"$T/team.out"; echo "rc $(cat "$d/rc")" >>"$T/team.out"
run "$d" status; norm "$d/out" >>"$T/team.out"; echo "rc $(cat "$d/rc")" >>"$T/team.out"
cat >"$T/team.calls.want" <<'EOT'
compose version
version --format {{.Server.Version}}
info --format {{.OperatingSystem}}
image inspect --format {{.Id}} lanternfish/daemon:9.9.9
compose run --help
volume inspect qs-test_conf
compose version --short
compose -p qs-test --profile tools -f HERE/compose.yaml -f HERE/compose.team.yaml ps -a -q lanternfish
inspect -f {{.State.Running}} c0ffee
compose -p qs-test --profile tools -f HERE/compose.yaml -f HERE/compose.team.yaml ps -a -q lanternfish
inspect -f {{.State.Running}} c0ffee
compose -p qs-test --profile tools -f HERE/compose.yaml -f HERE/compose.team.yaml up -d --no-build --pull never --remove-orphans --wait --wait-timeout 300 net lanternfish
compose -p qs-test --profile tools -f HERE/compose.yaml -f HERE/compose.team.yaml ps -a -q lanternfish
inspect -f {{.State.StartedAt}} c0ffee
logs --since 2026-12-16T00:00:00Z c0ffee
compose -p qs-test --profile tools -f HERE/compose.yaml -f HERE/compose.team.yaml stop
compose -p qs-test --profile tools -f HERE/compose.yaml -f HERE/compose.team.yaml ps -a -q lanternfish
compose -p qs-test --profile tools -f HERE/compose.yaml -f HERE/compose.team.yaml logs --no-color --no-log-prefix lanternfish
compose -p qs-test --profile tools -f HERE/compose.yaml -f HERE/compose.team.yaml ps -a
EOT
cat >"$T/team.out.want" <<'EOT'
== starting
== waiting for the query listener (up to 5s)
open https://search.example:47443/ (members: QS principal list)
rc 0
rc 0
project:  qs-test (docs/operator-guide.md §1.0)
url:      https://search.example:47443/ (published on 127.0.0.1:47443)
image:    lanternfish/daemon:9.9.9
last generated config:
  configured: team evaluation; hosts: gitlab; trial ends 2027-01-01; certificate: sha256/0000000000000000000000000000000000000000000000000000000000000001
hosts:    no host problem logged so far (the first rounds may still be running: QS logs)
c0ffee
rc 0
EOT
if calls "$d" | cmp -s - "$T/team.calls.want"; then ok "team: start, stop, status make the same docker calls as before"; else
  bad "team: the docker calls changed"; calls "$d" | diff "$T/team.calls.want" - || true; fi
if cmp -s "$T/team.out" "$T/team.out.want"; then ok "team: start, stop, status print the same as before"; else
  bad "team: the output changed"; diff "$T/team.out.want" "$T/team.out" || true; fi
[[ ! -e "$d/home/.config" ]]; check "team: no lfrg file is written" $?

# ---------------------------------------------------------------- image gate

# up with an image whose quick start predates the TLS form: refused before
# anything is kept or generated (no init, no args, no conf volume).
d="$(new gate-up)"
rm -f "$d/fake/label"
run "$d" up --url https://example.invalid/r.git --port 47765
[[ "$(cat "$d/rc")" == 1 ]]; check "gate: up with an image without the TLS form exits 1" $? "$(tail -3 "$d/out")"
has "$d/out" "the image lanternfish/daemon:"; check "gate: the refusal names the image" $? "$(tail -3 "$d/out")"
has "$d/out" "nothing was written"; check "gate: the refusal says nothing was written" $? "$(tail -3 "$d/out")"
! calls_has "$d" ' init quickstart init'; check "gate: up runs no init" $?
! calls_has "$d" ' up -d '; check "gate: up starts nothing" $?
[[ ! -e "$d/state/qs-test/args" && ! -e "$d/fake/conf" ]]; check "gate: up keeps no arguments and makes no conf volume" $?
calls_has "$d" 'image inspect .*dev\.lanternfish\.quickstart-tls'; check "gate: the label is read with docker image inspect" $?

# up with the label: the label is read before init.
d="$(new gate-up-ok)"
run "$d" up --url https://example.invalid/r.git --port 47765
[[ "$(cat "$d/rc")" == 0 ]]; check "gate: up with the TLS form runs" $? "$(tail -3 "$d/out")"
l="$(grep -nE 'dev\.lanternfish\.quickstart-tls' "$d/fake/calls" | head -1 | cut -d: -f1)"
i="$(grep -nE ' init quickstart init' "$d/fake/calls" | head -1 | cut -d: -f1)"
[[ -n "$l" && -n "$i" && "$l" -lt "$i" ]]; check "gate: the label is read before init" $? "label $l init $i"

# An engine that cannot answer is not taken for an image without the label.
d="$(new gate-err)"
: >"$d/fake/inspect-fails"
run "$d" up --url https://example.invalid/r.git --port 47765
[[ "$(cat "$d/rc")" == 1 ]] && has "$d/out" "could not read the labels of the image"; check "gate: an engine error is named as such" $? "$(tail -3 "$d/out")"
! calls_has "$d" ' init quickstart init'; check "gate: no init after an engine error" $?

# start of a stopped solo quick start whose recorded image lacks the form.
d="$(new gate-start)"
solo_state "$d"
rm -f "$d/fake/label"
run "$d" start
[[ "$(cat "$d/rc")" == 1 ]] && has "$d/out" "the image lanternfish/daemon:9.9.9"; check "gate: start refuses an image without the TLS form" $? "$(tail -3 "$d/out")"
! calls_has "$d" ' up -d '; check "gate: start starts nothing" $?
! calls_has "$d" ' init quickstart init'; check "gate: start runs no init" $?

echo "$CHECKS checks, $FAILED failed"
[[ $FAILED == 0 ]]
