#!/usr/bin/env bash
# Tests ops/quickstart/quickstart.sh as a whole, with a fake `docker`
# first on PATH that logs every call and answers like an engine holding
# the quick start's image, volumes and containers. No real engine,
# network, HOME or image is used; lfrg is a stub that records its name.
# Run: bash ops/quickstart/quickstart-test.sh (exit 0 when every check
# passes). BASH=/bin/bash runs the script under another bash (macOS 3.2).
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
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
# Fake docker. State in $FAKE: image (the image is loaded; `load -i` makes it
# and keeps the archive as loaded), label (the
# quick-start TLS label's value), conf (the conf volume exists), container
# (the daemon's container exists), running, cert (init prints
# "certificate: <cert>"), composev (the version Compose reports;
# default 2.40.3), v6refuse (a publish on [::1] fails), upfail (a
# number: that many next ups fail for another reason, whatever the
# files), held (the port is held: compose up fails as Docker Desktop
# says it), heldlinux (the same, as a Linux engine says it), v6alloc (a
# container publishes [::1]:<port> already: a start with [::1] fails as
# Docker says it). Every call is logged to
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
    version)
      cv="$(cat "$FAKE/composev" 2>/dev/null || echo 2.40.3)"
      [[ "${2:-}" == --short ]] && echo "$cv" || echo "Docker Compose version v$cv"; exit 0 ;;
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
          # A solo init refuses without --tls-clients, as the image does.
          if [[ " $* " != *" --tls-clients "* ]]; then
            echo "this image's quickstart init needs the quick start script (quickstart.sh) of the same version as the image: use that script; nothing was written" >&2
            exit 1
          fi
          # --rotate-token: the next token, when the case set one.
          if [[ " $* " == *" --rotate-token "* && -e "$FAKE/token2" ]]; then mv -f "$FAKE/token2" "$FAKE/token"; fi
          if [[ -e "$FAKE/old-init" ]]; then
            echo "configured: 1 repositories (0 local, 1 by URL); skipped: 0; sign-in token: kept"
          else
            # skips: lines init prints for skipped directories, one each.
            sk=0
            ns=0
            if [[ -e "$FAKE/skips" ]]; then
              cat "$FAKE/skips"; sk="$(wc -l <"$FAKE/skips" | tr -d ' ')"
              # A symlink out of the folder is named, not counted.
              ns="$(grep -vc '(symlink' "$FAKE/skips" || true)"
            fi
            echo "certificate ends: 2099-01-01T00:00:00Z (unix 4070908800)"
            echo "configured: 1 repositories (0 local, 1 by URL); skipped: $sk; not searched: $ns; sign-in token: new; certificate: $(cat "$FAKE/cert" 2>/dev/null || echo new) $(cat "$FAKE/pin")"
          fi
          exit 0 ;;
      esac
      exit 0 ;;
    up)
      if [[ -e "$FAKE/held" ]]; then
        echo "Error response from daemon: ports are not available: exposing port TCP $(cat "$FAKE/held") -> 127.0.0.1:0: listen tcp4 $(cat "$FAKE/held"): bind: address already in use" >&2
        exit 1
      fi
      if [[ -e "$FAKE/heldlinux" ]]; then
        echo "Error response from daemon: failed to set up container networking: driver failed programming external connectivity on endpoint qs-test-net-1 (0123): failed to bind host port for $(cat "$FAKE/heldlinux"):172.18.0.2:18765/tcp: listen tcp6 $(cat "$FAKE/heldlinux"): bind: address already in use" >&2
        exit 1
      fi
      if [[ -e "$FAKE/v6alloc" && "$files" == *compose.v6.yaml* ]]; then
        echo "Error response from daemon: driver failed programming external connectivity on endpoint qs-test-net-1 (0123): Bind for [::1]:47765 failed: port is already allocated" >&2
        exit 1
      fi
      n="$(cat "$FAKE/upfail" 2>/dev/null || echo 0)"
      if ((n > 0)); then
        echo $((n - 1)) >"$FAKE/upfail"
        echo "dependency failed to start: container qs-test-net-1 is unhealthy" >&2
        exit 1
      fi
      if [[ -e "$FAKE/v6refuse" && "$files" == *compose.v6.yaml* ]]; then
        echo "Error response from daemon: failed to set up container networking: driver failed programming external connectivity: Error starting userland proxy: listen tcp6 [::1]:8765: socket: address family not supported by protocol" >&2
        exit 1
      fi
      # What lfrg's token file held when the containers were started.
      cat "$HOME/.config/lanternfish/quickstart-$LF_PROJECT.token" >"$FAKE/token-at-up" 2>/dev/null || true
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
  "load -i") cp "$3" "$FAKE/loaded" && : >"$FAKE/image"; exit ;;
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
# Fake ip: the host has ::1 on lo when $FAKE/v6 exists. Logged like docker.
cat >"$T/bin/ip" <<'EOF'
#!/bin/bash
printf 'ip %s\n' "$*" >>"$FAKE/calls"
if [[ "$*" == "-6 addr show dev lo" && -e "$FAKE/v6" ]]; then
  printf '1: lo: <LOOPBACK,UP,LOWER_UP> mtu 65536 state UNKNOWN qlen 1000\n    inet6 ::1/128 scope host noprefixroute\n'
fi
exit 0
EOF
chmod 0755 "$T/bin/ip"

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
  local sd=(LF_STATE_DIR="$d/state")
  [[ "${SD:-1}" == 1 ]] || sd=()
  env -i PATH="$T/bin:/usr/bin:/bin" HOME="$d/home" FAKE="$d/fake" TMPDIR="$T" \
    ${sd[@]+"${sd[@]}"} LF_WAIT_S=5 LF_PROJECT="${PROJ:-qs-test}" \
    ${EXTRA_ENV[@]+"${EXTRA_ENV[@]}"} \
    "$RUNBASH" "$QS" "$@" >"$d/out" 2>&1 </dev/null
  echo $? >"$d/rc"
}

# run_in DIR CWD PATH-PREFIX ARGS...: run, from CWD, with PATH-PREFIX first on PATH.
run_in() {
  local d="$1" cwd="$2" pre="$3"
  shift 3
  (cd "$cwd" && env -i PATH="$pre:$T/bin:/usr/bin:/bin" HOME="$d/home" FAKE="$d/fake" TMPDIR="$T" \
    LF_STATE_DIR="$d/state" LF_WAIT_S=5 LF_PROJECT="${PROJ:-qs-test}" \
    ${EXTRA_ENV[@]+"${EXTRA_ENV[@]}"} \
    "$RUNBASH" "$QS" "$@" >"$d/out" 2>&1 </dev/null)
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
  local d="$1" st="${SDIR:-$1/state}/${PROJ:-qs-test}"
  mkdir -p "$st"
  cat >"$st/args" <<EOT
image=lanternfish/daemon:9.9.9
port=${PORTV:-47765}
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
    >"$st/init.out"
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
: >"$d/fake/conf"; : >"$d/fake/container"; : >"$d/fake/v6"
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
l="$(grep -nE 'dev\.lanternfish\.quickstart-tls' "$d/fake/calls" | sed -n 1p | cut -d: -f1)"
i="$(grep -nE ' init quickstart init' "$d/fake/calls" | sed -n 1p | cut -d: -f1)"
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

# ---------------------------------------------------------------- an image archive

# The default image is not loaded and its archive lies in LF_IMAGE_DIR with
# its sum: it is loaded. Here with an output that refuses every write: the
# bash of macOS (3.2) keeps the text of such a write and adds it to its next
# output, a file or the value of a $(...), unless the write was in a subshell.
d="$(new archive-shut)"
rm -f "$d/fake/image"
v="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$HERE/../../Cargo.toml")"
a="lanternfish-daemon-$v-arm64.tar.gz"
mkdir "$d/images"
printf 'an image archive\n' >"$d/images/$a"
if command -v sha256sum >/dev/null 2>&1; then sum="$(sha256sum <"$d/images/$a")"; else sum="$(shasum -a 256 <"$d/images/$a")"; fi
printf '%s  %s\n' "${sum%% *}" "$a" >"$d/images/IMAGE-SHA256SUMS"
env -i PATH="$T/bin:/usr/bin:/bin" HOME="$d/home" FAKE="$d/fake" TMPDIR="$T" LF_STATE_DIR="$d/state" LF_WAIT_S=5 \
  LF_PROJECT=qs-test LF_IMAGE_DIR="$d/images" \
  "$RUNBASH" "$QS" up --url https://example.invalid/r.git --port 47765 1</dev/null 2>"$d/err" </dev/null
[[ -n "$v" ]] && grep -E "^load -i .*/$a\$" "$d/fake/calls" >/dev/null && cmp -s "$d/images/$a" "$d/fake/loaded"
check "archive: with an output that refuses every write the archive is still loaded" $? "$(tail -3 "$d/err")"
! grep -rE '== loading|checksum matches|compare that file' "$d" >/dev/null
check "archive: ... and no part of the message is in a file of the run or in a call of docker" $? "$(grep -rlE '== loading|checksum matches|compare that file' "$d" | tr '\n' ' ')"
# That bites under bash 3.2 alone. On every system: in load_archive, which
# runs as a condition, no message is written outside a subshell.
body="$(sed -n '/^load_archive() {$/,/^}$/p' "$QS")"
printf '%s\n' "$body" | grep -E '^ +\(say "== loading .*\)$' >/dev/null && ! printf '%s\n' "$body" | grep -E '(^|[^(])(say|printf|echo) ' >/dev/null
check "archive: load_archive writes its message in a subshell" $? "$(printf '%s\n' "$body" | grep -nE '(^|[^(])(say|printf|echo) ')"

# ---------------------------------------------------------------- lfrg's files and the banner

# A stub lfrg in its own directory: $1 the directory, made 0755.
stub_lfrg() { mkdir -p "$1"; chmod 0755 "$1"; printf '#!/bin/sh\nexit 0\n' >"$1/lfrg"; chmod 0755 "$1/lfrg"; }
URL=https://example.invalid/r.git

d="$(new files)"
run "$d" up --url "$URL" --port 47765
[[ "$(cat "$d/rc")" == 0 ]]; check "files: up runs" $? "$(tail -3 "$d/out")"
cfg="$d/home/.config/lanternfish"
printf '%s\n# lfrg setup: server=https://127.0.0.1:47765 pin=%s\n' "$TOKEN" "$PIN1" >"$T/tok.want"
cmp -s "$T/tok.want" "$cfg/quickstart-qs-test.token"; check "files: the token file holds the token and its binding to the server and pin" $?
cmp -s "$T/tok.want" "$d/fake/token-at-up"; check "files: the token file is written before the containers start" $?
cat >"$T/toml.want" <<EOT
# written by lanternfish quickstart.sh (project qs-test); \`quickstart.sh destroy\` removes it
server = "https://127.0.0.1:47765"
token_file = "$cfg/quickstart-qs-test.token"
pin = "$PIN1"
EOT
cmp -s "$T/toml.want" "$cfg/client.toml"; check "files: client.toml names https, the token file and the pin, nothing else" $? "$(cat "$cfg/client.toml" 2>/dev/null)"
cmp -s "$T/toml.want" "$cfg/quickstart-qs-test/lanternfish/client.toml"; check "files: the project's own config home has the same client.toml" $?
modes="$(for f in "$cfg" "$cfg/quickstart-qs-test" "$cfg/quickstart-qs-test/lanternfish" "$cfg/client.toml" "$cfg/quickstart-qs-test.token" "$cfg/quickstart-qs-test/lanternfish/client.toml"; do
  ls -ldn "$f" 2>&1 | awk '{ printf "%s ", substr($1, 1, 10) }'; done)"
[[ "$modes" == "drwx------ drwx------ drwx------ -rw------- -rw------- -rw------- " ]]; check "files: directories 0700, files 0600" $? "$modes"
! grep -qE -- '--transport http|Bearer|curl ' "$d/out"; check "banner: no http transport line, no Bearer, no curl" $?
has "$d/out" "  open:     https://127.0.0.1:47765/"; check "banner: the https address" $?
has "$d/out" "  certificate: $PIN1"; check "banner: the certificate's pin" $?
has "$d/out" "  claude mcp add lanternfish -- lfrg mcp"; check "banner: with no lfrg found, still the lfrg mcp line" $? "$(grep 'mcp add' "$d/out")"
has "$d/out" "lfrg is not installed"; check "banner: with no lfrg found, how to install it" $?
[[ "$(grep -cxF "            $TOKEN" "$d/out")" == 1 ]]; check "banner: the token alone on its line, once" $?
has "$d/out" "lfrg:     configured ($cfg/client.toml, pinned)"; check "banner: lfrg is configured and pinned" $?

# fingerprint works for a solo quick start.
run "$d" fingerprint
[[ "$(cat "$d/rc")" == 0 && "$(cat "$d/out")" == "$PIN1" ]]; check "fingerprint: a solo quick start's pin" $? "$(tail -3 "$d/out")"

# LF_LFRG names lfrg; the banner prints the path as given.
d="$(new lfrg-env)"
stub_lfrg "$T/lfrg-env-bin"
EXTRA_ENV=(LF_LFRG="$T/lfrg-env-bin/lfrg")
run "$d" up --url "$URL" --port 47765
EXTRA_ENV=()
has "$d/out" "  claude mcp add lanternfish -- $T/lfrg-env-bin/lfrg mcp"; check "lfrg: LF_LFRG is the one named" $? "$(grep 'mcp add' "$d/out")"
has "$d/out" "check:  $T/lfrg-env-bin/lfrg whoami"; check "lfrg: and in the check line" $?

# Skipped directories (R175): up names each with its remedy, says every
# answer is incomplete until they are fixed, and status says the same.
d="$(new skipped)"
stub_lfrg "$d/home/.local/bin"
cat >"$d/fake/skips" <<'EOT'
skipped: shallow (shallow_clone: run `git -C shallow fetch --unshallow`, then up again)
skipped: has space (name)
EOT
run "$d" up --url "$URL" --port 47765
[[ "$(cat "$d/rc")" == 0 ]]; check "skipped: up succeeds" $? "$(tail -3 "$d/out")"
has "$d/out" 'skipped: shallow (shallow_clone: run `git -C shallow fetch --unshallow`, then up again)'; check "skipped: up names the shallow clone with its remedy" $?
has "$d/out" 'skipped: has space (name)'; check "skipped: up names the name with a space" $?
has "$d/out" "  skipped:  2 (listed above; again: "; check "skipped: the banner counts them" $? "$(grep 'skipped:' "$d/out")"
has "$d/out" "2 of them may hide a repository: every answer says it is"; check "skipped: the banner says every answer is incomplete" $? "$(grep -A3 'skipped:' "$d/out")"
run "$d" status
has "$d/out" 'skipped: shallow (shallow_clone: run `git -C shallow fetch --unshallow`, then up again)'; check "skipped: status names the remedy" $? "$(cat "$d/out")"
# A symlink out of the folder only: named, and answers stay complete.
d="$(new skipped-link)"
stub_lfrg "$d/home/.local/bin"
printf 'skipped: out (symlink: it points out of the folder, so it is not searched (not counted as missing))\n' >"$d/fake/skips"
run "$d" up --url "$URL" --port 47765
has "$d/out" "  skipped:  1 (listed above; again: "; check "skipped: a symlink out is counted in the banner's list" $? "$(grep 'skipped:' "$d/out")"
! has "$d/out" "may hide a repository"; check "skipped: a symlink out does not make answers incomplete" $?

# A relative LF_LFRG and a relative PATH entry are skipped; ~/.local/bin/lfrg is next.
d="$(new lfrg-rel)"
stub_lfrg "$d/rel/bin"
stub_lfrg "$d/home/.local/bin"
EXTRA_ENV=(LF_LFRG=./bin/lfrg)
run_in "$d" "$d/rel" bin up --url "$URL" --port 47765
EXTRA_ENV=()
has "$d/out" "  claude mcp add lanternfish -- $d/home/.local/bin/lfrg mcp"; check "lfrg: a relative LF_LFRG and PATH entry are skipped" $? "$(grep 'mcp add' "$d/out")"

# The first absolute PATH entry holding lfrg wins over ~/.local/bin.
d="$(new lfrg-path)"
stub_lfrg "$T/lfrg-path-bin"
stub_lfrg "$d/home/.local/bin"
run_in "$d" "$d" "$T/lfrg-path-bin" up --url "$URL" --port 47765
has "$d/out" "  claude mcp add lanternfish -- $T/lfrg-path-bin/lfrg mcp"; check "lfrg: found on PATH" $? "$(grep 'mcp add' "$d/out")"

# An lfrg found but refused: no paste line at all (the name lfrg alone
# could run the refused one through Claude Code's PATH), why, what to do,
# and the command that prints the line once that is done.
has_line() { grep -qxF -- "$2" "$1"; }
no_bare_lfrg() { ! grep -qE '(^|[ =])lfrg (mcp|whoami)' "$1" && ! grep -q 'claude mcp add' "$1"; }
refused_text() { # refused_text DIR LABEL: what every refused case prints
  [[ "$(cat "$1/rc")" == 0 ]] && no_bare_lfrg "$1/out"
  check "lfrg: no line that can run the refused lfrg ($2)" $? "$(grep -E 'mcp add|whoami' "$1/out")"
  has "$1/out" "            No line to paste yet. lfrg was not used: "
  check "lfrg: no line to paste yet, said ($2)" $? "$(grep -A8 '^  agents:' "$1/out")"
  has_line "$1/out" "            this one. What to do:"; check "lfrg: why there is none ($2)" $? "$(grep -A8 '^  agents:' "$1/out")"
  has_line "$1/out" "            Then run $QS rotate-token: it prints the line to paste (and a"
  check "lfrg: the command that prints it ($2)" $? "$(grep -A8 '^  agents:' "$1/out")"
  ! has "$1/out" "lfrg is not installed"; check "lfrg: and not called not installed ($2)" $?
}
OTHER_LFRG="              use an lfrg that you or root own, in a directory only you or root can write (LF_LFRG names it)"

# An lfrg in a directory others can write (the user's own) is refused.
d="$(new lfrg-ow)"
stub_lfrg "$T/lfrg-ow-bin"
chmod 0757 "$T/lfrg-ow-bin"
EXTRA_ENV=(LF_LFRG="$T/lfrg-ow-bin/lfrg")
run_in "$d" "$d" "$T/lfrg-ow-bin" up --url "$URL" --port 47765
EXTRA_ENV=()
refused_text "$d" "others can write"
has_line "$d/out" "              chmod go-w $T/lfrg-ow-bin"; check "lfrg: chmod go-w the user's own directory" $? "$(grep -A8 '^  agents:' "$d/out")"

# On macOS the banner names lfrg open with the lfrg of the paste line, above
# the https address; elsewhere, or with no usable lfrg, it does not. A fake
# uname first on PATH says which system this is.
for os in Darwin Linux; do
  mkdir -p "$T/uname-$os"
  printf '#!/bin/sh\necho %s\n' "$os" >"$T/uname-$os/uname"
  chmod 0755 "$T/uname-$os/uname"
done
OPEN_TEXT="            opens lanternfish in your browser, signed in: no certificate"
d="$(new open-mac)"
stub_lfrg "$T/lfrg-open-bin"
EXTRA_ENV=(LF_LFRG="$T/lfrg-open-bin/lfrg")
run_in "$d" "$d" "$T/uname-Darwin" up --url "$URL" --port 47765
EXTRA_ENV=()
has_line "$d/out" "  browser:  $T/lfrg-open-bin/lfrg open"; check "open: macOS names lfrg open with the lfrg of the paste line" $? "$(grep -B1 -A3 '^  browser:' "$d/out")"
has_line "$d/out" "$OPEN_TEXT"; check "open: and says what it does" $?
grep -A3 '^  browser:' "$d/out" | tail -1 | grep -xF "  open:     https://127.0.0.1:47765/" >/dev/null
check "open: the https address follows it" $? "$(grep -A3 '^  browser:' "$d/out")"
has "$d/out" "  claude mcp add lanternfish -- $T/lfrg-open-bin/lfrg mcp"; check "open: the paste line names the same lfrg" $?
d="$(new open-linux)"
EXTRA_ENV=(LF_LFRG="$T/lfrg-open-bin/lfrg")
run_in "$d" "$d" "$T/uname-Linux" up --url "$URL" --port 47765
EXTRA_ENV=()
! grep -qE '^  browser:|lfrg open' "$d/out"; check "open: no lfrg open line on Linux" $? "$(grep -E 'browser:|lfrg open' "$d/out")"
has_line "$d/out" "  open:     https://127.0.0.1:47765/"; check "open: Linux keeps the https address" $?
d="$(new open-none)"
run_in "$d" "$d" "$T/uname-Darwin" up --url "$URL" --port 47765
! grep -qE '^  browser:|lfrg open' "$d/out"; check "open: no lfrg open line when no lfrg is found" $? "$(grep -E 'browser:|lfrg open' "$d/out")"
has_line "$d/out" "  open:     https://127.0.0.1:47765/"; check "open: the https address without lfrg" $?
d="$(new open-refused)"
EXTRA_ENV=(LF_LFRG="$T/lfrg-ow-bin/lfrg")
run_in "$d" "$d" "$T/uname-Darwin:$T/lfrg-ow-bin" up --url "$URL" --port 47765
EXTRA_ENV=()
refused_text "$d" "on macOS"
! grep -qE '^  browser:|lfrg open' "$d/out"; check "open: no lfrg open line when the lfrg found is refused" $? "$(grep -E 'browser:|lfrg open' "$d/out")"
d="$(new open-project)"
mkdir -p "$d/home/.config/lanternfish"
printf 'server = "https://real.example"\n' >"$d/home/.config/lanternfish/client.toml"
EXTRA_ENV=(LF_LFRG="$T/lfrg-open-bin/lfrg")
run_in "$d" "$d" "$T/uname-Darwin" up --url "$URL" --port 47765
EXTRA_ENV=()
has_line "$d/out" "  browser:  XDG_CONFIG_HOME=$d/home/.config/lanternfish/quickstart-qs-test $T/lfrg-open-bin/lfrg open"
check "open: the project's own config home, as in the paste line" $? "$(grep '^  browser:' "$d/out")"

# Who owns lfrg and its directory: the user or root only. No second user
# here, so a fake ls (first on PATH) shows the owner (and group) the case
# names in $FAKE/owner ("PATH UID [GID]" lines) and is otherwise the real one.
mkdir -p "$T/ls-owner"
cat >"$T/ls-owner/ls" <<'EOF'
#!/bin/bash
out="$(/bin/ls "$@")" || exit
uid="$(awk -v p="${!#}" '$1 == p { print $2 }' "$FAKE/owner" 2>/dev/null)"
gid="$(awk -v p="${!#}" '$1 == p { print $3 }' "$FAKE/owner" 2>/dev/null)"
if [[ -n "$uid" ]]; then printf '%s\n' "$out" | awk -v u="$uid" -v g="$gid" '{ $3 = u; if (g != "") $4 = g; print }'; else printf '%s\n' "$out"; fi
EOF
chmod 0755 "$T/ls-owner/ls"
# The file another user owns, named by LF_LFRG alone; the directory
# another user owns, found on PATH alone.
for what in file dir; do
  d="$(new "lfrg-owner-$what")"
  stub_lfrg "$T/lfrg-owner-$what"
  if [[ $what == file ]]; then
    o="$T/lfrg-owner-$what/lfrg" pre="$T/ls-owner"
    EXTRA_ENV=(LF_LFRG="$T/lfrg-owner-$what/lfrg")
  else
    o="$T/lfrg-owner-$what" pre="$T/ls-owner:$T/lfrg-owner-$what"
  fi
  printf '%s 4242\n' "$o" >"$d/fake/owner"
  run_in "$d" "$d" "$pre" up --url "$URL" --port 47765
  EXTRA_ENV=()
  if [[ $what == file ]]; then w=""; else w=" (its directory $o)"; fi
  has "$d/out" "lfrg was not used: $T/lfrg-owner-$what/lfrg$w is owned by uid 4242, not by you or root"
  check "lfrg: the refused one is named, with why ($what)" $? "$(grep -A3 '^  agents:' "$d/out")"
  refused_text "$d" "$what another user owns"
  has_line "$d/out" "$OTHER_LFRG"; check "lfrg: use another lfrg ($what)" $? "$(grep -A8 '^  agents:' "$d/out")"
done
# ~/.local/bin writable by a group that is not root's, admin or the
# user's own (0775 with a shared group): what to do is said.
d="$(new lfrg-group)"
stub_lfrg "$d/home/.local/bin"
chmod 0775 "$d/home/.local/bin"
printf '%s %s 4343\n' "$d/home/.local/bin" "$(id -u)" >"$d/fake/owner"
run_in "$d" "$d" "$T/ls-owner" up --url "$URL" --port 47765
has "$d/out" "lfrg was not used: $d/home/.local/bin/lfrg (its directory $d/home/.local/bin) can be written by its group (gid 4343)"
check "lfrg: a group-writable ~/.local/bin is named, with why" $? "$(grep -A8 '^  agents:' "$d/out")"
has_line "$d/out" "              chmod go-w $d/home/.local/bin"; check "lfrg: and what to do" $? "$(grep -A8 '^  agents:' "$d/out")"
refused_text "$d" "group-writable"
# Once that is done, rotate-token prints the line with that lfrg.
chmod go-w "$d/home/.local/bin"
: >"$d/fake/owner"
run_in "$d" "$d" "$T/ls-owner" rotate-token
has "$d/out" "  claude mcp add lanternfish -- $d/home/.local/bin/lfrg mcp"
check "lfrg: after chmod go-w, rotate-token prints the line" $? "$(grep -A8 '^  agents:' "$d/out")"
! has "$d/out" "No line to paste yet"; check "lfrg: and no refusal" $?
# A directory that is not the user's own, or a sticky shared one: no
# chmod (the user cannot, and must not on a shared directory); use
# another lfrg.
d="$(new lfrg-root-group)"
stub_lfrg "$T/lfrg-root-group"
chmod 0775 "$T/lfrg-root-group"
printf '%s 0 4343\n' "$T/lfrg-root-group" >"$d/fake/owner"
run_in "$d" "$d" "$T/ls-owner:$T/lfrg-root-group" up --url "$URL" --port 47765
has "$d/out" "lfrg was not used: $T/lfrg-root-group/lfrg (its directory $T/lfrg-root-group) can be written by its group (gid 4343)"
check "lfrg: a group-writable directory root owns is named, with why" $? "$(grep -A8 '^  agents:' "$d/out")"
! has "$d/out" "chmod"; check "lfrg: no chmod for a directory root owns" $? "$(grep chmod "$d/out")"
has_line "$d/out" "$OTHER_LFRG"; check "lfrg: use another lfrg (root's directory)" $? "$(grep -A8 '^  agents:' "$d/out")"
refused_text "$d" "root's directory"
d="$(new lfrg-sticky)"
stub_lfrg "$T/lfrg-sticky"
chmod 1777 "$T/lfrg-sticky"
run_in "$d" "$d" "$T/lfrg-sticky" up --url "$URL" --port 47765
has "$d/out" "lfrg was not used: $T/lfrg-sticky/lfrg (its directory $T/lfrg-sticky) can be written by others"
check "lfrg: a sticky shared directory is named, with why" $? "$(grep -A8 '^  agents:' "$d/out")"
! has "$d/out" "chmod"; check "lfrg: no chmod for a sticky shared directory" $? "$(grep chmod "$d/out")"
has_line "$d/out" "$OTHER_LFRG"; check "lfrg: use another lfrg (sticky directory)" $? "$(grep -A8 '^  agents:' "$d/out")"
# The per-project form: no paste line either.
d="$(new lfrg-mine-refused)"
mkdir -p "$d/home/.config/lanternfish"
printf 'server = "https://real.example"\n' >"$d/home/.config/lanternfish/client.toml"
stub_lfrg "$T/lfrg-mine-refused"
chmod 0757 "$T/lfrg-mine-refused"
run_in "$d" "$d" "$T/lfrg-mine-refused" up --url "$URL" --port 47765
refused_text "$d" "per-project form"
! has "$d/out" "the lines above use it"; check "lfrg: the config note names no lines above" $? "$(grep -A1 'was left alone' "$d/out")"
d="$(new lfrg-owner-root)"
stub_lfrg "$T/lfrg-owner-root"
printf '%s 0\n%s 0\n' "$T/lfrg-owner-root/lfrg" "$T/lfrg-owner-root" >"$d/fake/owner"
EXTRA_ENV=(LF_LFRG="$T/lfrg-owner-root/lfrg")
run_in "$d" "$d" "$T/ls-owner" up --url "$URL" --port 47765
EXTRA_ENV=()
has "$d/out" "  claude mcp add lanternfish -- $T/lfrg-owner-root/lfrg mcp"; check "lfrg: one root owns is used" $? "$(grep 'mcp add' "$d/out")"

# A client.toml of the user's own stays byte-identical; the per-project form is printed.
d="$(new mine)"
mkdir -p "$d/home/.config/lanternfish"
printf 'server = "https://real.example"\n' >"$d/home/.config/lanternfish/client.toml"
cp "$d/home/.config/lanternfish/client.toml" "$T/mine.toml"
run "$d" up --url "$URL" --port 47765
cmp -s "$T/mine.toml" "$d/home/.config/lanternfish/client.toml"; check "mine: the user's client.toml is left byte-identical" $?
has "$d/out" "  claude mcp add --env XDG_CONFIG_HOME=$d/home/.config/lanternfish/quickstart-qs-test --transport stdio lanternfish-qs-test -- lfrg mcp"
check "mine: the per-project agent line" $? "$(grep 'mcp add' "$d/out")"
has "$d/out" "check:  XDG_CONFIG_HOME=$d/home/.config/lanternfish/quickstart-qs-test lfrg whoami"; check "mine: the per-project check line" $?
! grep -q LANTERNFISH_SERVER "$d/out"; check "mine: no LANTERNFISH_SERVER advice (it cannot pin)" $?

# Two quick starts in the state directory: the per-project form; client.toml is still written.
d="$(new two)"
mkdir -p "$d/state/other"; printf 'team=0\n' >"$d/state/other/args"
run "$d" up --url "$URL" --port 47765
has "$d/out" "  claude mcp add --env XDG_CONFIG_HOME=$d/home/.config/lanternfish/quickstart-qs-test --transport stdio lanternfish-qs-test -- lfrg mcp"
check "two: the per-project agent line" $? "$(grep 'mcp add' "$d/out")"
sed "s#$T/files/#$d/#" "$T/toml.want" | cmp -s - "$d/home/.config/lanternfish/client.toml"
check "two: the marked client.toml is written for the last up" $?

# lfrg's config directory must be private: a link is refused, a group-writable one made 0700.
d="$(new cfglink)"
mkdir -p "$d/home/.config" "$T/cfglink-target"
ln -s "$T/cfglink-target" "$d/home/.config/lanternfish"
run "$d" up --url "$URL" --port 47765
[[ "$(cat "$d/rc")" == 1 ]] && has "$d/out" "is not a private directory of yours"; check "cfg: a linked config directory is refused" $? "$(tail -3 "$d/out")"
! calls_has "$d" ' up -d '; check "cfg: and nothing is started" $?
d="$(new cfggw)"
mkdir -p "$d/home/.config/lanternfish"; chmod 0775 "$d/home/.config/lanternfish"
run "$d" up --url "$URL" --port 47765
[[ "$(ls -ldn "$d/home/.config/lanternfish" | cut -c1-10)" == drwx------ ]]; check "cfg: a group-writable config directory is made 0700" $?

# ---------------------------------------------------------------- a new token at every start

TOKEN2=ZYXWVUTSRQPONMLKJIHGFEDCBAzyxwvutsrqponmlkj
PIN2="sha256/$(printf '%064d' 2)"
ctoken() { head -1 "$1/home/.config/lanternfish/quickstart-${PROJ:-qs-test}.token" 2>/dev/null; }

# up passes --rotate-token to init.
d="$(new up-rotates)"
run "$d" up --url "$URL" --port 47765
calls_has "$d" ' init quickstart init .* --rotate-token'; check "rotate: up passes --rotate-token to init" $?
calls_has "$d" ' init quickstart init .* --tls-clients( |$)'; check "tls-clients: up passes --tls-clients to init" $?
! grep -q 'the certificate was renewed\|now serves https' "$d/out"; check "rotate: a first up prints no renewal or move text" $?

# start of a stopped solo quick start: image label, init with a new token,
# check-config, lfrg's files with that token, then the containers.
d="$(new start-stopped)"
solo_state "$d"
printf '%s\n' "$TOKEN2" >"$d/fake/token2"
printf 'kept' >"$d/fake/cert"
run "$d" start
[[ "$(cat "$d/rc")" == 0 ]]; check "start: a stopped quick start starts" $? "$(tail -3 "$d/out")"
calls_has "$d" ' init quickstart init .* --rotate-token'; check "start: init runs with --rotate-token" $?
calls_has "$d" ' init quickstart init .* --tls-clients( |$)'; check "tls-clients: start passes --tls-clients to init" $?
calls_has "$d" ' check$| run --rm --no-deps -T .*check'; check "start: check-config runs" $?
[[ "$(head -1 "$d/fake/token-at-up" 2>/dev/null)" == "$TOKEN2" ]]; check "start: lfrg's token file holds the new token before the containers start" $?
[[ "$(ctoken "$d")" == "$TOKEN2" ]]; check "start: the token file holds the new token" $?
l="$(grep -nE 'dev\.lanternfish\.quickstart-tls' "$d/fake/calls" | sed -n 1p | cut -d: -f1)"
i="$(grep -nE ' init quickstart init' "$d/fake/calls" | sed -n 1p | cut -d: -f1)"
u="$(grep -nE ' up -d ' "$d/fake/calls" | sed -n 1p | cut -d: -f1)"
[[ -n "$l" && -n "$i" && -n "$u" && "$l" -lt "$i" && "$i" -lt "$u" ]]; check "start: label, then init, then compose up" $? "label $l init $i up $u"
has "$d/out" "open https://127.0.0.1:47765/ (certificate $PIN1)"; check "start: says the https address and the pin" $? "$(tail -3 "$d/out")"
has "$d/out" "the sign-in token is new at every start"; check "start: says the token is new at every start" $?
! has "$d/out" "the certificate was renewed"; check "start: a kept certificate prints no renewal line" $?

# status: a warning when the certificate has fewer than 30 days left
# (init's `certificate ends:` line), and none otherwise.
ends_in() { # ends_in DIR DAYS: init.out names an end DAYS days from now (plus an hour)
  local st="$1/state/qs-test" e
  e=$(( $(date +%s) + $2 * 86400 + 3600 ))
  { printf 'certificate ends: 2099-01-01T00:00:00Z (unix %s)\n' "$e"
    printf 'configured: 1 repositories (0 local, 1 by URL); skipped: 0; sign-in token: new; certificate: new %s\n' "$PIN1"
  } >"$st/init.out"
}
d="$(new status-soon)"
solo_state "$d"
ends_in "$d" 10
run "$d" status
[[ "$(cat "$d/rc")" == 0 ]]; check "expiry: status runs" $? "$(tail -3 "$d/out")"
has "$d/out" "warning: the certificate ends in 10 days: run $QS stop, then $QS start, to renew it"
check "expiry: status warns under 30 days" $? "$(grep -i warn "$d/out")"
d="$(new status-ended)"
solo_state "$d"
ends_in "$d" -3
run "$d" status
has "$d/out" "warning: the certificate has ended: run $QS stop, then $QS start, to renew it"
check "expiry: status says an ended certificate has ended" $? "$(grep -i warn "$d/out")"
d="$(new status-later)"
solo_state "$d"
ends_in "$d" 31
run "$d" status
[[ "$(cat "$d/rc")" == 0 ]] && ! grep -qi 'warning' "$d/out"; check "expiry: no warning with 30 days or more" $? "$(grep -i warn "$d/out")"
d="$(new status-noline)"
solo_state "$d"
run "$d" status
[[ "$(cat "$d/rc")" == 0 ]] && ! grep -qi 'warning' "$d/out"; check "expiry: no line, no warning" $? "$(tail -3 "$d/out")"

# rotate-token: init with a new token and --tls-clients.
d="$(new rotate-token)"
solo_state "$d"
: >"$d/fake/running"
printf '%s\n' "$TOKEN2" >"$d/fake/token2"
printf 'kept' >"$d/fake/cert"
run "$d" rotate-token
[[ "$(cat "$d/rc")" == 0 ]]; check "rotate-token: a running solo quick start gets a new token" $? "$(tail -3 "$d/out")"
calls_has "$d" ' init quickstart init .* --rotate-token'; check "rotate-token: init runs with --rotate-token" $?
calls_has "$d" ' init quickstart init .* --tls-clients( |$)'; check "tls-clients: rotate-token passes --tls-clients to init" $?
[[ "$(ctoken "$d")" == "$TOKEN2" ]]; check "rotate-token: the token file holds the new token" $?

# start on a running solo quick start does nothing.
d="$(new start-running)"
solo_state "$d"
: >"$d/fake/running"
run "$d" start
[[ "$(cat "$d/rc")" == 0 ]] && has "$d/out" "the quick start is running (https://127.0.0.1:47765/); nothing changed"
check "start: a running quick start is left as it is" $? "$(tail -3 "$d/out")"
! calls_has "$d" ' init quickstart init| up -d | restart '; check "start: no init, no compose up, no restart when running" $?

# A renewed certificate: the restart line.
d="$(new renew)"
solo_state "$d"
printf 'new' >"$d/fake/cert"; printf '%s\n' "$PIN2" >"$d/fake/pin"
run "$d" start
has "$d/out" "the certificate was renewed (new fingerprint $PIN2): restart your Claude Code"; check "renew: start prints the restart line" $? "$(tail -3 "$d/out")"
grep -q "pin = \"$PIN2\"" "$d/home/.config/lanternfish/client.toml"; check "renew: client.toml pins the new certificate" $?

# down no longer says the token is kept (team: unchanged, above).
d="$(new down)"
solo_state "$d"
run "$d" down
has "$d/out" "the data is kept" && ! has "$d/out" "token are kept"; check "down: the data is kept, the token is new at every start" $? "$(cat "$d/out")"

# ---------------------------------------------------------------- set up before TLS

# A kept state whose init output names no certificate. LF_PROJECT and
# LF_STATE_DIR are not the defaults, and the paths hold a space and a
# quote: the printed command, run through the shell, gives these words.
before_tls() {
  local d="$1" st="${SDIR:-$1/state}/${PROJ:-qs-test}"
  solo_state "$d"
  printf 'configured: 1 repositories (1 local, 1 by URL); skipped: 0; sign-in token: kept\n' >"$st/init.out"
  sed -i.bak -e "s#^repos=.*#repos=$REPOS_Q#" -e 's/^uid=.*/uid=501/' -e 's/^gid=.*/gid=20/' -e 's/^memory=.*/memory=6g/' "$st/args"
  rm -f "$st/args.bak"
}
REPOS_Q="/src/my repos/it's"
for c in start rotate-token; do
  d="$(new "before $c")"
  before_tls "$d"
  run "$d" "$c"
  [[ "$(cat "$d/rc")" == 1 ]]; check "before TLS: $c exits 1" $? "$(tail -3 "$d/out")"
  has "$d/out" "This quick start was set up by an older quickstart.sh: it must be set up"; check "before TLS: $c says it must be set up again" $?
  ! calls_has "$d" ' up -d | init quickstart init| restart '; check "before TLS: $c starts nothing and runs no init" $?
  line="$(sed -n 's/^  \(LF_PROJECT=.*\)$/\1/p' "$d/out")"
  words="$(eval "set -- $line"; printf '%s|' "$@")"
  want="LF_PROJECT=qs-test|LF_STATE_DIR=$d/state|$QS|up|--repos|$REPOS_Q|--url-file|$d/state/qs-test/urls|--port|47765|--memory|6g|--disk-floor-gb|5|"
  [[ "$words" == "$want" ]]; check "before TLS: $c prints the up command, quoted" $? "$words"
  [[ "$(cat "$d/state/qs-test/urls" 2>/dev/null)" == "$URL" ]]; check "before TLS: the kept URLs are in the file it names" $?
done
d="$(new "before status")"
before_tls "$d"
run "$d" status
[[ "$(cat "$d/rc")" == 0 ]] && has "$d/out" "url:      http://127.0.0.1:47765/" && has "$d/out" "must be set up"
check "before TLS: status names the http address and the command" $? "$(head -5 "$d/out")"
# The default project and state directory: no LF_PROJECT or LF_STATE_DIR.
d="$(new "before default")"
PROJ=lanternfish-quickstart SDIR="$d/home/.local/state/lanternfish-quickstart" before_tls "$d"
PROJ=lanternfish-quickstart SD=0 run "$d" start
line="$(grep -A1 '^image, if you run from a checkout' "$d/out" | tail -1 | sed 's/^  //')"
words="$(eval "set -- $line"; printf '%s|' "$@")"
[[ "$words" == "$QS|up|--repos|$REPOS_Q|--url-file|$d/home/.local/state/lanternfish-quickstart/lanternfish-quickstart/urls|--port|47765|--memory|6g|--disk-floor-gb|5|" ]]
check "before TLS: with the defaults, no LF_PROJECT or LF_STATE_DIR" $? "$words"
# up moves it over: a new token, TLS, and the move text.
d="$(new "before up")"
before_tls "$d"
run "$d" up --url "$URL" --port 47765
calls_has "$d" ' init quickstart init .* --rotate-token'; check "before TLS: up runs init with --rotate-token" $?
calls_has "$d" ' init quickstart init .* --tls-clients( |$)'; check "tls-clients: up over a quick start from before TLS passes --tls-clients" $?
has "$d/out" "This quick start now serves https with its own certificate, and the sign-in"; check "before TLS: up prints the move text" $? "$(tail -3 "$d/out")"
has "$d/out" "the 'claude mcp add' line above."; check "before TLS: the move text points at the line above" $? "$(tail -8 "$d/out")"
# With the lfrg found refused there is no line above: the move text says
# which command prints it.
d="$(new "before up refused")"
before_tls "$d"
stub_lfrg "$T/before-refused-bin"
chmod 0757 "$T/before-refused-bin"
run_in "$d" "$d" "$T/before-refused-bin" up --url "$URL" --port 47765
has "$d/out" "This quick start now serves https with its own certificate, and the sign-in"; check "before TLS: up prints the move text (lfrg refused)" $? "$(tail -3 "$d/out")"
! has "$d/out" "line above"; check "before TLS: no line above is named when there is none" $? "$(tail -10 "$d/out")"
has "$d/out" "rotate-token prints once lfrg can be used"; check "before TLS: the command that prints the line is named" $? "$(tail -10 "$d/out")"

# ---------------------------------------------------------------- [::1] and a held port

v6_in_up() { grep -E ' up -d ' "$1/fake/calls" | sed -n "${2:-1}p" | grep 'compose\.v6\.yaml' >/dev/null; }

d="$(new v6-yes)"
: >"$d/fake/v6"
run "$d" up --url "$URL" --port 47765
v6_in_up "$d"; check "v6: with ::1 on the host, compose.v6.yaml is in the compose files" $?
has "$d/out" "It listens on this machine's loopback only (127.0.0.1 and [::1])"; check "v6: the banner names both addresses" $? "$(grep -A1 'single-user' "$d/out")"
d="$(new v6-no)"
run "$d" up --url "$URL" --port 47765
! v6_in_up "$d"; check "v6: without ::1, it is not" $?
has "$d/out" "It listens on this machine's loopback only (127.0.0.1)"; check "v6: the banner names 127.0.0.1 alone" $? "$(grep -A1 'single-user' "$d/out")"

# The engine refuses the [::1] publish: started on 127.0.0.1 alone, said once, kept.
d="$(new v6-refused)"
solo_state "$d"
: >"$d/fake/v6"; : >"$d/fake/v6refuse"
run "$d" start
[[ "$(cat "$d/rc")" == 0 ]]; check "v6: a refused [::1] publish still starts" $? "$(tail -3 "$d/out")"
v6_in_up "$d" 1 && ! v6_in_up "$d" 2; check "v6: tried with [::1], then on 127.0.0.1 alone" $?
has "$d/out" "this Docker engine cannot publish on [::1]; the quick start listens on 127.0.0.1 only (use https://127.0.0.1:47765/, not localhost)"
check "v6: the note" $?
[[ "$(cat "$d/state/qs-test/v6" 2>/dev/null)" == off ]]; check "v6: off is kept" $?
rm -f "$d/fake/running" "$d/fake/calls"
run "$d" start
! v6_in_up "$d" && ! has "$d/out" "cannot publish on [::1]"; check "v6: the next start leaves it off and says nothing" $?
ups() { grep -cE ' up -d ' "$1/fake/calls"; }
[[ "$(cat "$d/state/qs-test/v6" 2>/dev/null)" == off && "$(ups "$d")" == 1 ]]; check "v6: one start, still off" $?

# Off is kept only when [::1] fails twice and 127.0.0.1 alone works
# between and after: with [::1], without, with [::1] again, without.
d="$(new v6-refused-order)"
solo_state "$d"
: >"$d/fake/v6"; : >"$d/fake/v6refuse"
run "$d" start
[[ "$(ups "$d")" == 4 ]] && v6_in_up "$d" 1 && ! v6_in_up "$d" 2 && v6_in_up "$d" 3 && ! v6_in_up "$d" 4
check "v6: off is kept after [::1] failed again once 127.0.0.1 alone worked" $? "$(grep -E ' up -d ' "$d/fake/calls")"

# A start that fails once for another reason (a check not healthy yet)
# is no reason to drop [::1]: it is tried again with [::1], works, and
# nothing is kept.
d="$(new v6-transient)"
solo_state "$d"
: >"$d/fake/v6"; echo 1 >"$d/fake/upfail"
run "$d" start
[[ "$(cat "$d/rc")" == 0 ]]; check "v6: a start that failed once for another reason still starts" $? "$(tail -3 "$d/out")"
[[ ! -e "$d/state/qs-test/v6" ]]; check "v6: a failure of another kind keeps nothing" $?
! has "$d/out" "cannot publish on [::1]"; check "v6: and says nothing about [::1]" $?
v6_in_up "$d" "$(ups "$d")"; check "v6: the start that worked has [::1]" $? "$(grep -E ' up -d ' "$d/fake/calls")"
has "$d/out" "qs-test-net-1 is unhealthy"; check "v6: the failure is shown as it is" $?

# Failing with and without [::1]: reported as itself, nothing kept.
d="$(new v6-fails)"
solo_state "$d"
: >"$d/fake/v6"; echo 9 >"$d/fake/upfail"
run "$d" start
[[ "$(cat "$d/rc")" == 1 ]] && has "$d/out" "the containers did not start, with or without [::1] (above)"; check "v6: a start failing either way fails" $? "$(tail -3 "$d/out")"
[[ ! -e "$d/state/qs-test/v6" ]] && ! has "$d/out" "cannot publish on [::1]"; check "v6: and keeps nothing" $?
[[ "$(ups "$d")" == 2 ]]; check "v6: two starts, then it stops" $? "$(grep -E ' up -d ' "$d/fake/calls")"

# Kept by mistake (an engine that can publish [::1] now, or an earlier
# start): up tries [::1] again and keeps nothing when it works; start
# keeps to 127.0.0.1.
d="$(new v6-recover)"
solo_state "$d"
: >"$d/fake/v6"; printf 'off\n' >"$d/state/qs-test/v6"
run "$d" start
! v6_in_up "$d"; check "v6: start keeps a kept off" $?
rm -f "$d/fake/running" "$d/fake/calls"
run "$d" up --url "$URL" --port 47765
[[ "$(cat "$d/rc")" == 0 ]] && v6_in_up "$d" && [[ "$(ups "$d")" == 1 ]]; check "v6: up tries [::1] again" $? "$(tail -3 "$d/out")"
[[ ! -e "$d/state/qs-test/v6" ]]; check "v6: up clears off when [::1] works" $?

# A port held by another program, as the engine reports it: named, no fallback.
for a in '[::1]' 127.0.0.1; do
  d="$(new "held $a")"
  solo_state "$d"
  : >"$d/fake/v6"; printf '%s:47765' "$a" >"$d/fake/held"
  run "$d" start
  [[ "$(cat "$d/rc")" == 1 ]] && has "$d/out" "port 47765 on $a is held by another program, so the quick start cannot start."
  check "held: compose's refusal on $a is named" $? "$(tail -3 "$d/out")"
  has "$d/out" "lfrg, and agents set up through lfrg, send nothing to it."; check "held: lfrg sends nothing ($a)" $?
  [[ "$(grep -cE ' up -d ' "$d/fake/calls")" == 1 ]]; check "held: no second try on 127.0.0.1 alone ($a)" $?
done

# The same as a Linux engine says it ("address already in use" alone).
d="$(new "held linux")"
solo_state "$d"
: >"$d/fake/v6"; printf '[::1]:47765' >"$d/fake/heldlinux"
run "$d" start
[[ "$(cat "$d/rc")" == 1 ]] && has "$d/out" "port 47765 on [::1] is held by another program, so the quick start cannot start."
check "held: a Linux engine's refusal on [::1] is named" $? "$(tail -3 "$d/out")"
[[ "$(grep -cE ' up -d ' "$d/fake/calls")" == 1 && ! -e "$d/state/qs-test/v6" ]]; check "held: no second try and nothing kept (Linux wording)" $?

# A container that already publishes [::1]:<port>: held, not an engine
# that cannot publish there; nothing kept.
d="$(new "held by a container")"
solo_state "$d"
: >"$d/fake/v6"; : >"$d/fake/v6alloc"
run "$d" start
[[ "$(cat "$d/rc")" == 1 ]] && has "$d/out" "port 47765 on [::1] is held by another program, so the quick start cannot start."
check "held: a port another container publishes on [::1] is named as held" $? "$(tail -3 "$d/out")"
[[ ! -e "$d/state/qs-test/v6" ]] && ! has "$d/out" "cannot publish on [::1]"; check "held: and nothing is kept (container)" $?
[[ "$(grep -cE ' up -d ' "$d/fake/calls")" == 1 ]]; check "held: one start (container)" $?

# A listener of another program on the port, seen before anything runs.
# A port found free now, below the ports a system gives to whoever asks for
# any: a test server started meanwhile does not get it.
free_port() {
  python3 -c '
import random, socket
for port in random.sample(range(20000, 32000), 200):
    s = socket.socket()
    try:
        s.bind(("127.0.0.1", port))
    except OSError:
        continue
    print(port)
    break'
}
hold() { # hold FAMILY ADDR PORT: a listener until the test kills it; prints its pid
  # Emptied here, not only by the job below: the wait must not read the
  # "ready" of the listener before.
  : >"$T/hold.out"
  python3 -c '
import socket, sys, time
s = socket.socket(socket.AF_INET6 if sys.argv[1] == "6" else socket.AF_INET)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind((sys.argv[2], int(sys.argv[3]))); s.listen(8)
print("ready", flush=True); time.sleep(60)' "$@" >"$T/hold.out" 2>&1 &
  local pid=$! i=0
  while ! grep -q ready "$T/hold.out" 2>/dev/null && ((i < 50)); do sleep 0.1; i=$((i + 1)); done
  printf '%s' "$pid"
}
for fam in 4 6; do
  if [[ $fam == 6 ]]; then a='[::1]' ad=::1; else a=127.0.0.1 ad=127.0.0.1; fi
  p="$(free_port)"
  d="$(new "listener $fam")"
  PORTV=$p solo_state "$d"
  : >"$d/fake/v6"
  pid="$(hold "$fam" "$ad" "$p")"
  if grep -q ready "$T/hold.out"; then
    run "$d" start
    [[ "$(cat "$d/rc")" == 1 ]] && has "$d/out" "port $p on $a is held by another program"; check "held: a listener on $a is named before anything runs" $? "$(tail -3 "$d/out")"
    ! calls_has "$d" ' init quickstart init| up -d '; check "held: no init and no start ($a)" $?
  elif [[ $fam == 6 ]] && grep -qiE 'not available|not supported' "$T/hold.out"; then
    echo "skip held: this host has no ::1 to listen on"
  else
    bad "held: could not listen on $a:$p for the test: $(cat "$T/hold.out")"
  fi
  kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
done

# ------------------------------------------------------- Compose version

# Solo: Compose older than 2.20.2 cannot read the compose files; refused
# with the version named, before anything runs. 2.20.2 itself passes.
for cv in 2.20.0 2.19.1 1.29.2; do
  d="$(new "compose $cv")"
  printf '%s' "$cv" >"$d/fake/composev"
  run "$d" up --url https://example.invalid/r.git --port 47765
  [[ "$(cat "$d/rc")" == 1 ]] && has "$d/out" "needs Docker Compose 2.20.2 or later" && has "$d/out" "reports '$cv'"
  check "compose: solo up with Compose $cv is refused, naming the version" $? "$(tail -3 "$d/out")"
  ! calls_has "$d" 'run|up -d|image inspect'; check "compose: nothing ran with Compose $cv" $?
done
d="$(new "compose 2.20.2")"
printf '2.20.2' >"$d/fake/composev"
run "$d" up --url https://example.invalid/r.git --port 47765
[[ "$(cat "$d/rc")" == 0 ]]; check "compose: solo up with Compose 2.20.2 runs" $? "$(tail -3 "$d/out")"
# The version as Docker Desktop prints it (a suffix after the number).
d="$(new "compose desktop")"
printf '2.38.2-desktop.1' >"$d/fake/composev"
run "$d" up --url https://example.invalid/r.git --port 47765
[[ "$(cat "$d/rc")" == 0 ]]; check "compose: a version with a suffix (2.38.2-desktop.1) is read" $? "$(tail -3 "$d/out")"
# A version that cannot be read is left to Compose itself.
d="$(new "compose unreadable")"
printf 'dev' >"$d/fake/composev"
run "$d" up --url https://example.invalid/r.git --port 47765
[[ "$(cat "$d/rc")" == 0 ]] && ! has "$d/out" "needs Docker Compose"; check "compose: a version that cannot be read is left to Compose" $? "$(tail -3 "$d/out")"
# A stopped solo quick start's start checks it too.
d="$(new "compose start")"
solo_state "$d"
printf '2.20.1' >"$d/fake/composev"
run "$d" start
[[ "$(cat "$d/rc")" == 1 ]] && has "$d/out" "needs Docker Compose 2.20.2 or later"
check "compose: solo start with Compose 2.20.1 is refused" $? "$(tail -3 "$d/out")"
# Team keeps its own floor and wording (2.24.4).
d="$(new "compose team")"
printf '2.20.0' >"$d/fake/composev"
mkdir -p "$d/state/qs-test"
printf 'image=lanternfish/daemon:9.9.9\nport=47765\nrepos=\nuid=\ngid=\nmemory=4g\ndisk_floor_gb=5\nteam=1\nname=search.example\n' >"$d/state/qs-test/args"
: >"$d/fake/conf"
run "$d" start
[[ "$(cat "$d/rc")" == 1 ]] && has "$d/out" "up --team needs Docker Compose 2.24.4 or later" && ! has "$d/out" "2.20.2"
check "compose: team start keeps its 2.24.4 floor and text" $? "$(tail -3 "$d/out")"

echo "$CHECKS checks, $FAILED failed"
[[ $FAILED == 0 ]]
