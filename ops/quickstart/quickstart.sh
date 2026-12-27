#!/usr/bin/env bash
# lanternfish quick start: single-user evaluation on this machine
# (operator guide §1.0).
#
#   quickstart.sh up --repos DIR            index a directory of git repositories
#   quickstart.sh up --url URL [--url URL]  index public https:// repositories
#   quickstart.sh up --url-file FILE        the same, one URL per line (# comments)
#       [--port N] (default 8765)  [--memory SIZE] (default 4g)
#       [--disk-floor-gb N] (default 5)
#   quickstart.sh up --team --name NAME HOST...   a team evaluation over TLS
#       (operator guide §4.1.1): members are enrolled one by one, each with
#       their own token, and see what their own host account may read.
#       HOST is one or more of:
#         --gitlab URL --sync-token-file FILE [--ca-file FILE]
#         --bbc-workspace W --bbc-perms-token-file FILE --bbc-inventory-token-file FILE
#         --host-file FILE [--host-secret-file FILE]...  (other kinds: [[host]] tables)
#       [--publish ADDR] (default: the one address of this machine NAME
#       resolves to; 0.0.0.0 for every interface)  [--trial-ends YYYY-MM-DD]
#       (default 30 days, at most 90)  [--rotate-cert] (a new certificate:
#       members re-pin)  [--port N] (default 8443)
#   quickstart.sh principal add|lookup|list|rotate|extend|revoke ...   (team) members
#   quickstart.sh fingerprint    the certificate's sha256 pin
#   quickstart.sh token          print the sign-in token again
#   quickstart.sh rotate-token   new sign-in token; restarts the daemon
#   quickstart.sh status         containers, URL, what was configured and skipped
#   quickstart.sh logs [-f]      the daemon's (and the git sidecar's) log
#   quickstart.sh stop | start   stop or start the containers, keeping everything
#   quickstart.sh down           remove the containers, keep the data and the token
#   quickstart.sh destroy [--yes]  remove the containers, the data and the token
#
# Without --team it listens on the loopback only (127.0.0.1, and [::1]
# where the host has it and the engine can publish there), serves TLS with
# its own certificate, uses one generated sign-in token (a new one at every
# start), and grants every configured repository to that one token.
# Neither mode is a deployment: see the operator guide §1.5.
#
# `up` and `start` also write lfrg's files under ~/.config/lanternfish: a
# client.toml that pins the certificate (never over a client.toml it did
# not write) and a 0600 token file, so `lfrg whoami` works at once; `up`
# prints a `claude mcp add ... lfrg mcp` line to paste (LF_LFRG names the
# lfrg to use, else the first on PATH, else ~/.local/bin/lfrg).
#
# Needs Docker (Engine 28.0 or later on Linux, or Docker Desktop) with the
# compose plugin, and the image already loaded: it never pulls, builds or
# downloads anything. A missing default image is loaded from an archive
# in LF_IMAGE_DIR whose checksum matches (default ~/.local/share/lanternfish/images:
# lanternfish-daemon-<version>-<arch>.tar.gz with IMAGE-SHA256SUMS) when
# one is there (an offline hand-over: a public release publishes no image,
# and install.sh --try builds it before running this). Environment: LF_IMAGE (default
# lanternfish/daemon:<version>, or <version>-dirty if only that is loaded), LF_PROJECT (compose project, default
# lanternfish-quickstart), LF_STATE_DIR (where the arguments of `up` are
# kept, default ~/.local/state/lanternfish-quickstart), LF_WAIT_S (seconds
# to wait for the first index generation, default 900).
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
umask 077
export LC_ALL=C

HERE="$(cd "$(dirname "$0")" && pwd -P)"
# The name the commands it prints use: its own path, or, run through the
# installer's wrapper (which sets LF_QUICKSTART_CMD to exactly this), the
# wrapper's name. Any other value is ignored.
ME="$0"
[[ "${LF_QUICKSTART_CMD:-}" != lanternfish-quickstart ]] || ME=lanternfish-quickstart
unset LF_QUICKSTART_CMD
# Stamped with the release version when the release tarball is built
# (ops/release/build-inner.sh); from a checkout, read from Cargo.toml.
LF_VERSION_DEFAULT="@LF_VERSION@"
# Every command of this script (a test checks the docs name only these).
COMMANDS="up token rotate-token status logs stop start down destroy principal fingerprint"

PROJECT="${LF_PROJECT:-lanternfish-quickstart}"
STATE="${LF_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/lanternfish-quickstart}/$PROJECT"
WAIT_S="${LF_WAIT_S:-900}"
MIN_ENGINE_MAJOR=28

die() { printf 'quickstart.sh: %s\n' "$*" >&2; exit 1; }
# The header comment above, without the leading "# ".
help_text() { awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"; }
show_help() { help_text; exit 0; }
usage() { help_text >&2; exit 2; }
say() { printf '%s\n' "$*"; }

[[ "$PROJECT" =~ ^[a-z0-9][a-z0-9_-]*$ ]] || die "LF_PROJECT must be lowercase letters, digits, '-' and '_'"
[[ "$WAIT_S" =~ ^[0-9]+$ ]] || die "LF_WAIT_S must be a number of seconds"

# Where the operator guide is: in a checkout, beside the script (the
# quick-start archive), or two levels up (the release tarball).
guide() {
  if [[ -f "$HERE/../../docs/operator-guide.md" ]]; then
    printf '%s' "docs/operator-guide.md"
  elif [[ -f "$HERE/operator-guide.md" ]]; then
    printf '%s' "$HERE/operator-guide.md"
  elif [[ -f "$HERE/../../operator-guide.md" ]]; then
    printf '%s' "$(cd "$HERE/../.." && pwd -P)/operator-guide.md"
  else
    printf '%s' "operator-guide.md (in the release tarball)"
  fi
}

default_image() {
  local v="$LF_VERSION_DEFAULT"
  case "$v" in
    @*@) v="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$HERE/../../Cargo.toml" 2>/dev/null || true)" ;;
  esac
  [[ -n "$v" ]] || die "cannot tell the image version: set LF_IMAGE=lanternfish/daemon:<version>"
  printf 'lanternfish/daemon:%s' "$v"
}

# ------------------------------------------------------------- arguments

IMAGE="" PORT=8765 PORT_GIVEN=0 REPOS="" MEMORY=4g FLOOR=5 RUID="" RGID="" IMAGE_DEFAULT=0
URLS=()
# --team (R124 slice 3). The file flags are read once, by `up`, and never kept.
TEAM=0 NAME="" PUBLISH="" GITLAB="" BBC_WS="" TRIAL="" ROTATE_CERT=0
SYNC_TOKEN_FILE="" CA_FILE="" BBC_PERMS_FILE="" BBC_INV_FILE="" HOST_FILE=""
HOST_SECRETS=()
PIN="" HOSTS=""

# The `up` arguments are kept so that every other command uses the same
# compose files and variables. No secret is in them: check_args refuses a
# --url with '@', '?' or '#' before this runs.
save_state() {
  mkdir -p "$STATE"
  chmod 0700 "$STATE"
  {
    printf 'image=%s\n' "$IMAGE"
    printf 'port=%s\n' "$PORT"
    printf 'repos=%s\n' "$REPOS"
    printf 'uid=%s\n' "$RUID"
    printf 'gid=%s\n' "$RGID"
    printf 'memory=%s\n' "$MEMORY"
    printf 'disk_floor_gb=%s\n' "$FLOOR"
    local u
    for u in ${URLS[@]+"${URLS[@]}"}; do printf 'url=%s\n' "$u"; done
    printf 'team=%s\n' "$TEAM"
    printf 'name=%s\n' "$NAME"
    printf 'publish=%s\n' "$PUBLISH"
    printf 'gitlab=%s\n' "$GITLAB"
    printf 'bbc_workspace=%s\n' "$BBC_WS"
  } >"$STATE/args.tmp"
  mv -f "$STATE/args.tmp" "$STATE/args"
}

load_state() {
  [[ -f "$STATE/args" ]] || die "no quick start named '$PROJECT' here; run: $ME up --repos DIR (or --url URL)"
  local line key val
  while IFS= read -r line; do
    key="${line%%=*}" val="${line#*=}"
    case "$key" in
      image) IMAGE="$val" ;;
      port) PORT="$val" ;;
      repos) REPOS="$val" ;;
      uid) RUID="$val" ;;
      gid) RGID="$val" ;;
      memory) MEMORY="$val" ;;
      disk_floor_gb) FLOOR="$val" ;;
      url) URLS+=("$val") ;;
      team) TEAM="$val" ;;
      name) NAME="$val" ;;
      publish) PUBLISH="$val" ;;
      gitlab) GITLAB="$val" ;;
      bbc_workspace) BBC_WS="$val" ;;
      *) die "unexpected line in $STATE/args; remove the directory and run up again" ;;
    esac
  done <"$STATE/args"
  # Kept by an older version of this script, before check_args refused
  # credentials.
  local u
  for u in ${URLS[@]+"${URLS[@]}"}; do
    [[ "$u" != *[@?#]* ]] || die "the kept arguments ($STATE/args) hold a --url that may carry a credential ('@', '?' or '#'; not shown), written by an older quickstart.sh. Remove them with: $ME destroy --yes (also removes the index and the token), or delete that file and run up again with a URL without credentials"
  done
  check_args
}

# Shape checks only; `quickstart init` applies the full rules.
check_args() {
  [[ "$PORT" =~ ^[1-9][0-9]*$ ]] && ((PORT >= 1024 && PORT <= 65535)) || die "--port must be a number from 1024 to 65535"
  [[ "$MEMORY" =~ ^[1-9][0-9]*[kmgKMG]?$ ]] || die "--memory must look like 4g or 4096m"
  [[ "$FLOOR" =~ ^(0|[1-9][0-9]{0,5})$ ]] && ((FLOOR <= 100000)) || die "--disk-floor-gb must be a whole number of GB"
  [[ -n "$IMAGE" && "$IMAGE" != *[![:graph:]]* ]] || die "LF_IMAGE is empty or holds spaces or control characters"
  [[ "$TEAM" == 0 || "$TEAM" == 1 ]] || die "unexpected team setting in the kept arguments; run up again"
  if [[ $TEAM == 1 ]]; then
    check_team
    return 0
  fi
  if [[ -n "$REPOS" ]]; then
    [[ "$REPOS" != *[[:cntrl:]]* ]] || die "--repos: the path holds a control character (newline, tab, escape); rename the directory"
    [[ "$REPOS" == /* ]] || die "--repos must be absolute"
    [[ "$RUID" =~ ^[0-9]+$ && "$RGID" =~ ^[0-9]+$ && "$RUID" != 0 ]] || die "no non-root owner for --repos"
  fi
  local i=0 u
  for u in ${URLS[@]+"${URLS[@]}"}; do
    i=$((i + 1))
    # A GitHub SSH clone URL needs a key the container does not have: name
    # the https form. Only the fixed `git@github.com` user is matched, and
    # the path is shown only when it is plain name characters, so no
    # credential is ever echoed.
    case "$u" in
      git@github.com:*|ssh://git@github.com/*)
        local gh="${u#git@github.com:}"
        gh="${gh#ssh://git@github.com/}"
        gh="${gh#/}"
        if [[ "$gh" =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._/-]+$ ]]; then
          die "--url number $i: a GitHub SSH clone URL needs an SSH key, which the quick start does not have; use the https form: https://github.com/${gh}"
        fi
        die "--url number $i: a GitHub SSH clone URL needs an SSH key, which the quick start does not have; use the https form (https://github.com/OWNER/REPO.git)"
        ;;
    esac
    # First, before anything is kept or shown: a URL that may carry a
    # credential (user:token@host) or a token in a query or fragment. No
    # message shows a --url value, except the GitHub SSH message above, which
    # echoes a path of plain name characters only.
    [[ "$u" != *@* ]] || die "--url number $i: holds '@', a user name, password or token before the host (user:token@host); refused, and the URL is not shown or kept. The quick start fetches public repositories without credentials; private repositories need the deployment path ($(guide) §1.5)"
    [[ "$u" != *[?#]* ]] || die "--url number $i: holds a query or a fragment ('?' or '#'); refused, and the URL is not shown or kept. Give the repository's plain https:// clone URL"
    [[ "$u" == https://* ]] || die "--url number $i: only https:// URLs of public repositories are accepted"
    [[ "$u" != *[![:graph:]]* ]] || die "--url number $i: spaces, control characters and non-ASCII are refused"
    ((${#u} <= 4096)) || die "--url number $i: longer than 4096 bytes"
  done
  [[ -n "$REPOS" || ${#URLS[@]} -gt 0 ]] || die "nothing to index: give --repos DIR, --url URL or --url-file FILE"
}

# A dotted IPv4 address, each part 0-255 without a leading zero.
ipv4_ok() {
  [[ "$1" =~ ^[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}$ ]] || return 1
  local o rest="$1."
  while [[ -n "$rest" ]]; do
    o="${rest%%.*}" rest="${rest#*.}"
    [[ "$o" == 0 || "$o" != 0* ]] && ((10#$o <= 255)) || return 1
  done
}

# --name: a lowercase DNS name (a last label that is not all digits) or an
# IPv4 address; the member bundle's host rule (`lfrg setup`).
valid_name() {
  local n="$1" label='[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?'
  if [[ "$n" =~ ^[0-9.]+$ ]]; then
    # 0.0.0.0 names no machine a member can reach.
    [[ "$n" != 0.0.0.0 ]] && ipv4_ok "$n"
    return
  fi
  ((${#n} <= 253)) && [[ "$n" =~ ^$label(\.$label)*$ ]] && [[ ! "${n##*.}" =~ ^[0-9]+$ ]]
}

# --team's settings that are kept (shape checks; `quickstart init --team`
# applies the full rules).
check_team() {
  [[ -z "$REPOS" && ${#URLS[@]} -eq 0 ]] || die "--team refuses --repos and --url: plain-git repositories are granted per principal, and enrolled members have no grants (use --gitlab, --bbc-workspace or --host-file)"
  valid_name "$NAME" || die "--name must be a lowercase DNS name (search.corp.example) or an IPv4 address: the name members' agents and browsers use"
  [[ -z "$PUBLISH" ]] || ipv4_ok "$PUBLISH" || die "--publish must be an IPv4 address of this machine, or 0.0.0.0 for every interface"
  if [[ -n "$GITLAB" ]]; then
    [[ "$GITLAB" == https://* && "$GITLAB" != *[![:graph:]]* && "$GITLAB" != *[@?#]* ]] ||
      die "--gitlab must be the instance's plain https:// URL (no user, query or fragment)"
  fi
  [[ -z "$BBC_WS" || "$BBC_WS" =~ ^[A-Za-z0-9._-]{1,64}$ ]] || die "--bbc-workspace must be the workspace's slug"
}

parse_up() {
  local repos_arg="" have_repos=0 f line team_only=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --team) TEAM=1 ;;
      --name) [[ $# -ge 2 ]] || usage; NAME="$2"; team_only="$1"; shift ;;
      --publish) [[ $# -ge 2 ]] || usage; PUBLISH="$2"; team_only="$1"; shift ;;
      --trial-ends) [[ $# -ge 2 ]] || usage; TRIAL="$2"; team_only="$1"; shift ;;
      --gitlab) [[ $# -ge 2 ]] || usage; GITLAB="$2"; team_only="$1"; shift ;;
      --sync-token-file) [[ $# -ge 2 ]] || usage; SYNC_TOKEN_FILE="$2"; team_only="$1"; shift ;;
      --ca-file) [[ $# -ge 2 ]] || usage; CA_FILE="$2"; team_only="$1"; shift ;;
      --bbc-workspace) [[ $# -ge 2 ]] || usage; BBC_WS="$2"; team_only="$1"; shift ;;
      --bbc-perms-token-file) [[ $# -ge 2 ]] || usage; BBC_PERMS_FILE="$2"; team_only="$1"; shift ;;
      --bbc-inventory-token-file) [[ $# -ge 2 ]] || usage; BBC_INV_FILE="$2"; team_only="$1"; shift ;;
      --host-file) [[ $# -ge 2 ]] || usage; HOST_FILE="$2"; team_only="$1"; shift ;;
      --host-secret-file) [[ $# -ge 2 ]] || usage; HOST_SECRETS+=("$2"); team_only="$1"; shift ;;
      --rotate-cert) ROTATE_CERT=1; team_only="$1" ;;
      --repos) [[ $# -ge 2 ]] || usage; repos_arg="$2"; have_repos=1; shift ;;
      --url) [[ $# -ge 2 ]] || usage; URLS+=("$2"); shift ;;
      --url-file)
        [[ $# -ge 2 ]] || usage
        f="$2"; shift
        [[ -f "$f" && -r "$f" ]] || die "--url-file: cannot read the file"
        while IFS= read -r line || [[ -n "$line" ]]; do
          line="${line%$'\r'}"
          line="${line#"${line%%[![:space:]]*}"}"
          line="${line%"${line##*[![:space:]]}"}"
          [[ -z "$line" || "$line" == \#* ]] && continue
          URLS+=("$line")
        done <"$f"
        [[ ${#URLS[@]} -gt 0 ]] || die "--url-file: no URL in the file (only comments or blank lines)"
        ;;
      --port) [[ $# -ge 2 ]] || usage; PORT="$2"; PORT_GIVEN=1; shift ;;
      --memory) [[ $# -ge 2 ]] || usage; MEMORY="$2"; shift ;;
      --disk-floor-gb) [[ $# -ge 2 ]] || usage; FLOOR="$2"; shift ;;
      -h|--help) show_help ;;
      *) die "up: unknown argument (see $ME --help)" ;;
    esac
    shift
  done
  if [[ $TEAM == 1 ]]; then
    parse_team "$have_repos"
  elif [[ -n "$team_only" ]]; then
    die "$team_only is an option of up --team (a team evaluation; see $ME --help)"
  fi
  if [[ $have_repos == 1 ]]; then
    [[ "$repos_arg" != *[[:cntrl:]]* ]] || die "--repos: the path holds a control character (newline, tab, escape); rename the directory"
    [[ -d "$repos_arg" ]] || die "--repos: not a directory"
    REPOS="$(cd "$repos_arg" && pwd -P)" || die "--repos: cannot enter the directory"
    RUID="$(id -u)" RGID="$(id -g)"
    if [[ "$RUID" == 0 ]]; then
      # Under sudo: serve the directory as its owner, never as root.
      local owner
      owner="$(stat -c '%u %g' "$REPOS" 2>/dev/null || stat -f '%u %g' "$REPOS")"
      RUID="${owner%% *}" RGID="${owner##* }"
      [[ "$RUID" != 0 ]] || die "--repos is owned by root: the git sidecar never runs as root; use a directory you own"
    fi
  fi
  if [[ -n "${LF_IMAGE:-}" ]]; then IMAGE="$LF_IMAGE"; else IMAGE="$(default_image)" IMAGE_DEFAULT=1; fi
  check_args
}

# `up --team`'s own checks, before anything runs. $1: --repos was given.
parse_team() {
  [[ -n "$NAME" ]] || die "--team needs --name NAME: the DNS name (or IPv4 address) members use to reach this machine"
  [[ "$1" == 0 && ${#URLS[@]} -eq 0 ]] || die "--team refuses --repos and --url (and --url-file): plain-git repositories are granted per principal, and enrolled members have no grants (use --gitlab, --bbc-workspace or --host-file)"
  valid_name "$NAME" || die "--name must be a lowercase DNS name (search.corp.example) or an IPv4 address"
  [[ -z "$TRIAL" || "$TRIAL" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]] || die "--trial-ends must be a date YYYY-MM-DD (at most 90 days ahead)"
  [[ -z "$GITLAB" || -n "$SYNC_TOKEN_FILE" ]] || die "--gitlab needs --sync-token-file FILE (the sync administrator's PAT: read_api, sudo, read_repository)"
  [[ -n "$GITLAB" || ( -z "$SYNC_TOKEN_FILE" && -z "$CA_FILE" ) ]] || die "--sync-token-file and --ca-file go with --gitlab URL"
  if [[ -n "$BBC_WS" ]]; then
    [[ -n "$BBC_PERMS_FILE" && -n "$BBC_INV_FILE" ]] || die "--bbc-workspace needs --bbc-perms-token-file and --bbc-inventory-token-file"
  else
    [[ -z "$BBC_PERMS_FILE" && -z "$BBC_INV_FILE" ]] || die "--bbc-perms-token-file and --bbc-inventory-token-file go with --bbc-workspace W"
  fi
  [[ -n "$HOST_FILE" || ${#HOST_SECRETS[@]} -eq 0 ]] || die "--host-secret-file goes with --host-file"
  [[ -n "$GITLAB" || -n "$BBC_WS" || -n "$HOST_FILE" ]] || die "--team needs a permission-aware host: --gitlab URL, --bbc-workspace W or --host-file FILE"
  [[ -z "$PUBLISH" ]] || ipv4_ok "$PUBLISH" || die "--publish must be an IPv4 address of this machine, or 0.0.0.0 for every interface"
  local f
  for f in "$SYNC_TOKEN_FILE" "$CA_FILE" "$BBC_PERMS_FILE" "$BBC_INV_FILE" "$HOST_FILE" ${HOST_SECRETS[@]+"${HOST_SECRETS[@]}"}; do
    [[ -z "$f" || ( -f "$f" && -r "$f" ) ]] || die "up --team: cannot read one of the files given (--sync-token-file, --ca-file, --bbc-*-token-file, --host-file, --host-secret-file)"
  done
  # The team default is 8443; an explicit --port is kept, 8765 included.
  [[ $PORT_GIVEN == 1 ]] || PORT=8443
}

# The addresses of this machine (IPv4), one per line.
local_addrs() {
  if command -v ip >/dev/null 2>&1; then
    ip -o -4 addr show 2>/dev/null | awk '{ sub(/\/.*/, "", $4); print $4 }'
  else
    ifconfig 2>/dev/null | awk '$1 == "inet" { print $2 }'
  fi
}

# The IPv4 addresses $1 resolves to, one per line.
resolve_name() {
  if command -v getent >/dev/null 2>&1; then
    getent ahostsv4 "$1" 2>/dev/null | awk '{ print $1 }'
  elif command -v dscacheutil >/dev/null 2>&1; then
    dscacheutil -q host -a name "$1" 2>/dev/null | awk '$1 == "ip_address:" { print $2 }'
  fi
}

# --publish (design notes, not published; UX #10): as given (an IPv4 address,
# 0.0.0.0 included: TLS is always on with --team), else the one address of
# this machine --name resolves to. None or several are refused; a
# wildcard is never the default.
team_publish() {
  if [[ -n "$PUBLISH" ]]; then
    ipv4_ok "$PUBLISH" || die "--publish must be an IPv4 address of this machine, or 0.0.0.0 for every interface"
    return 0
  fi
  local ips mine ip found="" n=0
  if ipv4_ok "$NAME"; then ips="$NAME"; else ips="$(resolve_name "$NAME" || true)"; fi
  mine="$(local_addrs || true)"
  while IFS= read -r ip; do
    [[ -n "$ip" && "$ip" != 0.0.0.0 ]] && ipv4_ok "$ip" || continue
    printf '%s\n' "$mine" | grep -xF -- "$ip" >/dev/null || continue
    [[ " $found " != *" $ip "* ]] || continue
    found="${found:+$found }$ip"
    n=$((n + 1))
  done <<<"$ips"
  case "$n" in
    0) die "--name $NAME resolves to no address of this machine, so there is no address to publish on: pass --publish ADDR (an IPv4 address of this machine, or 0.0.0.0 for every interface)" ;;
    1) PUBLISH="$found" ;;
    *) die "--name $NAME resolves to several addresses of this machine ($found): choose one with --publish ADDR" ;;
  esac
}

# The team input on `quickstart init --team-input -`'s stdin: the
# operator's files, which the one-shot (uid 10001, no network) cannot read
# itself. Framed as `lf-team-input 1`, then `file NAME LENGTH`, the bytes
# and a newline per file, then `end`. Never in argv or the environment.
team_input() {
  printf 'lf-team-input 1\n'
  local spec name f flag n
  for spec in "gitlab.token|$SYNC_TOKEN_FILE|--sync-token-file" "gitlab-ca.pem|$CA_FILE|--ca-file" \
    "bbc-perms.token|$BBC_PERMS_FILE|--bbc-perms-token-file" "bbc-inventory.token|$BBC_INV_FILE|--bbc-inventory-token-file" \
    "hosts.toml|$HOST_FILE|--host-file"; do
    name="${spec%%|*}" f="${spec#*|}"
    flag="${f#*|}" f="${f%|*}"
    [[ -n "$f" ]] || continue
    n="$(wc -c <"$f" 2>/dev/null | tr -d ' ')" || die "$flag: cannot read the file"
    [[ "$n" =~ ^[0-9]+$ ]] || die "$flag: cannot read the file"
    printf 'file %s %s\n' "$name" "$n"
    cat -- "$f" || die "$flag: cannot read the file"
    printf '\n'
  done
  for f in ${HOST_SECRETS[@]+"${HOST_SECRETS[@]}"}; do
    n="$(wc -c <"$f" 2>/dev/null | tr -d ' ')" || die "--host-secret-file: cannot read the file"
    [[ "$n" =~ ^[0-9]+$ ]] || die "--host-secret-file: cannot read the file"
    printf 'file %s %s\n' "$(basename -- "$f")" "$n"
    cat -- "$f" || die "--host-secret-file: cannot read the file"
    printf '\n'
  done
  printf 'end\n'
}

# ------------------------------------------------------------- compose

FILES=()
RUNPULL=()

# Solo, on a host with an IPv6 loopback: compose.v6.yaml publishes the
# port on [::1] too, unless this engine could not (V6=off is kept in the
# state directory, see solo_compose_up; up tries [::1] again). Team: never (compose.team.yaml replaces
# the published port).
V6=0
setup_compose() {
  FILES=(-f "$HERE/compose.yaml")
  [[ -z "$REPOS" ]] || FILES+=(-f "$HERE/compose.repos.yaml")
  if [[ $TEAM == 1 ]]; then
    FILES+=(-f "$HERE/compose.team.yaml")
    export LF_PUBLISH="$PUBLISH"
  else
    V6=0
    if [[ "$(cat "$STATE/v6" 2>/dev/null || true)" != off ]] && has_v6_loopback; then
      V6=1
      FILES+=(-f "$HERE/compose.v6.yaml")
    fi
  fi
  export LF_IMAGE="$IMAGE" LF_PORT="$PORT" LF_MEMORY="$MEMORY"
  export LF_INDEX_MEMORY_MB="${LF_INDEX_MEMORY_MB:-1024}"
  if [[ -n "$REPOS" ]]; then
    export LF_REPOS="$REPOS" LF_UID="$RUID" LF_GID="$RGID"
  fi
}

dc() { docker compose -p "$PROJECT" --profile tools "${FILES[@]}" "$@"; }

# Whether this host has the IPv6 loopback address ::1 (Linux: on lo;
# macOS: on lo0).
has_v6_loopback() {
  if command -v ip >/dev/null 2>&1; then
    ip -6 addr show dev lo 2>/dev/null | grep 'inet6 ::1/128' >/dev/null
  else
    ifconfig lo0 2>/dev/null | grep 'inet6 ::1 ' >/dev/null
  fi
}

# `compose run`: never the daemon or the sidecar as a side effect, never a
# pull, no TTY (clean bytes through pipes).
dcrun() { dc run --rm --no-deps -T ${RUNPULL[@]+"${RUNPULL[@]}"} "$@"; }

services() {
  if [[ -n "$REPOS" ]]; then printf '%s\n' net git lanternfish; else printf '%s\n' net lanternfish; fi
}

# ------------------------------------------------------------- preflight

# --team: compose.team.yaml's `ports: !override` needs Docker Compose
# 2.24.4 or later (an older one may refuse the tag or merge the lists).
compose_override_ok() {
  local v
  v="$(docker compose version --short 2>/dev/null || true)"
  compose_at_least "$v" 2 24 4 && return 0
  die "up --team needs Docker Compose 2.24.4 or later (compose.team.yaml uses ports: !override); this one reports '$(compose_shown "$v")'. Upgrade Docker Compose (or Docker Desktop)"
}

# compose_at_least TEXT A B C: true when the first version number in TEXT
# (docker compose version, with or without --short) is A.B.C or later;
# status 2 when TEXT holds no version number.
compose_at_least() {
  local a b c
  [[ "$1" =~ ([0-9]+)\.([0-9]+)\.([0-9]+) ]] || return 2
  a=$((10#${BASH_REMATCH[1]})) b=$((10#${BASH_REMATCH[2]})) c=$((10#${BASH_REMATCH[3]}))
  ((a > $2 || (a == $2 && (b > $3 || (b == $3 && c >= $4)))))
}
# A version Compose reported, for a message.
compose_shown() { printf '%s' "${1:-nothing}" | head -c 40 | tr -c '[:alnum:].+_-' '?'; }

# Solo: the compose files use healthcheck.start_interval, which Compose
# before 2.20.2 refuses. A version that cannot be read is left to Compose.
compose_floor_ok() {
  local v="$1"
  v="${v#Docker Compose version }"
  v="${v#v}"
  local rc=0
  compose_at_least "$v" 2 20 2 || rc=$?
  [[ $rc != 1 ]] || die "the quick start needs Docker Compose 2.20.2 or later; this one reports '$(compose_shown "$v")'. Upgrade Docker Compose (or Docker Desktop)"
}

preflight_docker() {
  command -v docker >/dev/null 2>&1 || die "docker is not installed (Docker Engine 28.0+ on Linux, or Docker Desktop)"
  local v os
  v="$(docker compose version 2>/dev/null)" || die "the docker compose plugin is not installed"
  [[ $TEAM == 1 ]] || compose_floor_ok "$v"
  v="$(docker version --format '{{.Server.Version}}' 2>/dev/null)" || die "the Docker engine is not reachable (is it running? may this user use it?)"
  os="$(docker info --format '{{.OperatingSystem}}' 2>/dev/null || true)"
  case "$os" in
    *"Docker Desktop"*) ;;
    *)
      # Before 28.0, hosts on the same network segment could reach ports
      # published to 127.0.0.1 (operator guide §1.0, R14).
      local major="${v%%.*}"
      [[ "$major" =~ ^[0-9]+$ ]] || die "cannot read the Docker engine version ($v)"
      ((major >= MIN_ENGINE_MAJOR)) || die "Docker Engine $v is older than $MIN_ENGINE_MAJOR.0: it can expose ports published on 127.0.0.1 to the local network; upgrade Docker first"
      ;;
  esac
  resolve_image
  if docker compose run --help 2>/dev/null | grep -e '--pull' >/dev/null; then RUNPULL=(--pull never); fi
}

# The image must be loaded already. `scripts/release.sh --image
# --allow-dirty` (a checkout with any uncommitted or untracked file) tags
# it <version>-dirty: with the default image missing, that tag is used,
# with a note. Otherwise the refusal lists the lanternfish images that are
# loaded and names LF_IMAGE.
# Whether the engine holds the image $1: true, or false when docker answers
# "No such image" for it. Any other answer (no engine, no permission)
# stops: it is never taken for "not loaded", which would load an archive
# over the name of an image that is there.
image_present() {
  local err
  docker image inspect --format '{{.Id}}' "$1" >/dev/null 2>&1 && return 0
  if err="$(docker image inspect --format '{{.Id}}' "$1" 2>&1 >/dev/null)"; then
    die "could not tell whether the image $1 is loaded: docker image inspect failed, then did not"
  fi
  if printf '%s\n' "$err" | grep -xF -e "Error response from daemon: No such image: $1" -e "Error: No such image: $1" >/dev/null; then
    return 1
  fi
  die "could not tell whether the image $1 is loaded: docker image inspect gave: $(printf '%s' "$err" | tr -c '[:alnum:] ._:()/-' ' ' | cut -c1-200)"
}

resolve_image() {
  image_present "$IMAGE" && return 0
  if [[ $IMAGE_DEFAULT == 1 ]]; then
    load_archive && return 0
  fi
  if [[ $IMAGE_DEFAULT == 1 ]] && image_present "$IMAGE-dirty"; then
    say "note: $IMAGE is not loaded; using $IMAGE-dirty, built from a checkout with uncommitted or untracked files (scripts/release.sh --allow-dirty). Set LF_IMAGE to use another image." >&2
    IMAGE="$IMAGE-dirty"
    return 0
  fi
  local have
  have="$(docker image ls --format '{{.Repository}}:{{.Tag}}' lanternfish/daemon 2>/dev/null | grep -E '^[A-Za-z0-9._/-]+:[A-Za-z0-9._-]+$' | head -10 | sed 's/^/  /' || true)"
  [[ -z "$have" ]] || die "the image $IMAGE is not loaded. These lanternfish images are; to use one, set LF_IMAGE (LF_IMAGE=<image> $ME up ...):
$have"
  die "the image $IMAGE is not loaded. This script never pulls or builds. Either run the site installer with --try (install.sh --try DIR builds it from the signed release), build it from a checkout (scripts/release.sh --image), or load a carried-in archive (docker load -i lanternfish-daemon-<version>-<arch>.tar.gz), or set LF_IMAGE to the tag you have"
}

# The Docker engine's architecture as the image archives name it.
host_arch() {
  local a
  a="$(docker info --format '{{.Architecture}}' 2>/dev/null || true)"
  case "$a" in
    x86_64|amd64) printf 'amd64' ;;
    aarch64|arm64) printf 'arm64' ;;
    *) return 1 ;;
  esac
}

# Load the default image from a carried-in archive (R125; design notes, not published):
# LF_IMAGE_DIR (default ~/.local/share/lanternfish/images) holds
# lanternfish-daemon-<version>-<arch>.tar.gz and IMAGE-SHA256SUMS, as
# `scripts/release.sh --image-archive` writes them. The archive is loaded
# only when its sha256 matches its line in IMAGE-SHA256SUMS; a missing or
# different sum refuses, never loads. No archive at all returns 1 so the
# caller's refusal (which lists what is loaded) runs. Never pulls.
load_archive() {
  local dir="${LF_IMAGE_DIR:-${XDG_DATA_HOME:-${HOME:-/nonexistent}/.local/share}/lanternfish/images}"
  local v="${IMAGE#lanternfish/daemon:}" arch name f want got
  [[ "$v" != "$IMAGE" ]] || return 1
  arch="$(host_arch)" || return 1
  name="lanternfish-daemon-$v-$arch.tar.gz"
  f="$dir/$name"
  [[ -f "$f" && ! -L "$f" ]] || return 1
  [[ -f "$dir/IMAGE-SHA256SUMS" ]] || die "found $f but no IMAGE-SHA256SUMS next to it, so its checksum cannot be checked; it was not loaded. Put the IMAGE-SHA256SUMS that came with it in $dir"
  want="$(awk -v n="$name" '$2 == n || $2 == "*" n { print $1; exit }' "$dir/IMAGE-SHA256SUMS")"
  [[ "$want" =~ ^[0-9a-f]{64}$ ]] || die "IMAGE-SHA256SUMS in $dir has no line for $name; $f was not loaded"
  # Hash and load one private copy (umask 077, so a 0700 directory): the
  # file that was hashed is the file that is loaded, even if $f changes.
  local tmp copy
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/lf-image.XXXXXX")" || die "cannot make a temporary directory for the archive"
  copy="$tmp/$name"
  cp "$f" "$copy" || { rm -rf "$tmp"; die "cannot copy $f"; }
  if command -v sha256sum >/dev/null 2>&1; then
    got="$(sha256sum <"$copy" | awk '{print $1}')"
  else
    got="$(shasum -a 256 <"$copy" | awk '{print $1}')"
  fi
  [[ "$got" == "$want" ]] || { rm -rf "$tmp"; die "$f does not match its sha256 in IMAGE-SHA256SUMS; it was not loaded. Fetch it again"; }
  # In a subshell: this function runs as a condition, so a failed write does
  # not end the script, and bash 3.2 would add the text to the next $(...).
  (say "== loading $IMAGE from $f (checksum matches IMAGE-SHA256SUMS; compare that file with the published sums, this script cannot)")
  docker load -i "$copy" >/dev/null || { rm -rf "$tmp"; die "docker load of $f failed"; }
  rm -rf "$tmp"
  docker image inspect "$IMAGE" >/dev/null 2>&1 || die "$f loaded, but not as $IMAGE; set LF_IMAGE to the tag it holds"
}

# The solo quick start needs an image whose `quickstart init` serves TLS
# with its own certificate: the release image says so with this label,
# read with docker image inspect (nothing is started). Checked before
# anything is kept or generated. $1: what the refusal adds (what to do and
# what was left).
TLS_LABEL=dev.lanternfish.quickstart-tls
image_gate() {
  local v
  v="$(docker image inspect --format '{{with index . "Config"}}{{with index . "Labels"}}{{with index . "'"$TLS_LABEL"'"}}{{printf "%q" .}}{{end}}{{end}}{{end}}' "$IMAGE" 2>/dev/null)" ||
    die "could not read the labels of the image $IMAGE (docker image inspect failed); $1"
  [[ "$(printf '%s' "$v" | tr -d '\r\n')" == '"1"' ]] ||
    die "the image $IMAGE is from an earlier lanternfish: its quick start does not serve TLS with its own certificate, which this version of the quick start sets up. $1"
}

# The commit the image was built from (its OCI revision label), or empty.
image_commit() {
  docker image inspect -f '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$IMAGE" 2>/dev/null |
    tr -d '\r' | grep -E '^[0-9a-f]{40}$' || true
}

# HEAD of the checkout this script runs from, when it is one. A stamped
# script (from a release archive) is not in a checkout of lanternfish, even
# when it was unpacked inside some other git repository.
checkout_commit() {
  case "$LF_VERSION_DEFAULT" in @*@) ;; *) return 0 ;; esac
  git -C "$HERE" rev-parse HEAD 2>/dev/null | grep -E '^[0-9a-f]{40}$' || true
}

# Name the image's commit, and say so when it is not this checkout's.
note_image() {
  local c h
  c="$(image_commit)"
  if [[ -z "$c" ]]; then
    say "image: $IMAGE (no commit recorded in it)"
    return 0
  fi
  say "image: $IMAGE (commit ${c:0:12})"
  h="$(checkout_commit)"
  if [[ -n "$h" && "$h" != "$c" ]]; then
    say "note: the image's commit ${c:0:12} differs from this checkout (${h:0:12}); build or load the matching image if you expected the checkout's code"
  fi
}

# The host address the port is published on: 127.0.0.1, or --publish.
bind_addr() { if [[ $TEAM == 1 ]]; then printf '%s' "$PUBLISH"; else printf '127.0.0.1'; fi; }

# $1 the port; $2 the address (default: the one the port is published on).
port_open() {
  local a="${2:-$(bind_addr)}"
  [[ "$a" != 0.0.0.0 ]] || a=127.0.0.1
  (exec 3<>"/dev/tcp/$a/$1") 2>/dev/null
}

ours_on_port() {
  local p
  p="$(dc port net 18765 2>/dev/null || true)"
  if [[ $TEAM == 1 ]]; then
    [[ "$p" == "$(bind_addr):$PORT" ]]
  else
    printf '%s\n' "$p" | grep -xE "(127\.0\.0\.1|\[::1\]|::1):$PORT" >/dev/null
  fi
}

# Solo: the port is held by another program on $1 (127.0.0.1 or [::1]).
port_held() {
  die "port $PORT on $1 is held by another program, so the quick start cannot start.
lfrg, and agents set up through lfrg, send nothing to it. Stop that program, or choose
another port with up --port N (then restart your Claude Code sessions)."
}

preflight_port() {
  if [[ $TEAM == 1 ]]; then
    if port_open "$PORT" && ! ours_on_port; then
      die "port $PORT on $(bind_addr) is in use; choose another with --port"
    fi
    return 0
  fi
  if port_open "$PORT" 127.0.0.1 && ! ours_on_port; then port_held 127.0.0.1; fi
  if [[ $V6 == 1 ]] && port_open "$PORT" ::1 && ! ours_on_port; then port_held '[::1]'; fi
  return 0
}

preflight_disk() {
  local out avail need
  out="$(dcrun preflight </dev/null)" || die "could not measure free space on the data volume"
  avail="$(printf '%s\n' "$out" | awk 'NR == 2 {print $4}')"
  [[ "$avail" =~ ^[0-9]+$ ]] || die "could not read free space on the data volume"
  need=$(((FLOOR + 2) * 1024 * 1024))
  ((avail >= need)) || die "the data volume has $((avail / 1024 / 1024)) GB free; the index needs more than --disk-floor-gb $FLOOR plus 2 GB. Free space in Docker (on Docker Desktop: its disk image size) or lower --disk-floor-gb"
}

volume_exists() { docker volume inspect "${PROJECT}_$1" >/dev/null 2>&1; }

# ------------------------------------------------------------- steps

# What a refused up leaves (P8): with a quick start running, it keeps
# running as it was; otherwise nothing was started.
not_started() {
  if running; then
    printf 'the running quick start is unchanged and keeps running (fix the arguments and run up again)'
  else
    printf 'nothing was started'
  fi
}

# scan | init (local mode), or init alone; init's own lines are printed and
# kept for `status`. init never prints a token.
generate() {
  if [[ $TEAM == 1 ]]; then
    generate_team
    return 0
  fi
  local rotate=("$@") urlargs=() u
  for u in ${URLS[@]+"${URLS[@]}"}; do urlargs+=(--url "$u"); done
  # --tls-clients: this script writes lfrg's pinned files for the TLS form
  # init generates (an image's solo init refuses without it).
  local init=(quickstart init --conf /var/lib/lanternfish --port "$PORT" --disk-floor-gb "$FLOOR" --tls-clients)
  if [[ -n "$REPOS" ]]; then
    say "== scanning $REPOS (committed history only: uncommitted changes, untracked files and a checked-out commit that no local branch or tag points at are not indexed)"
    local name
    name="$(basename "$REPOS")"
    if ! dcrun scan quickstart scan --root /repos "--root-name=$name" "--host-root=$REPOS" </dev/null |
      dcrun init "${init[@]}" --repos-from - ${urlargs[@]+"${urlargs[@]}"} ${rotate[@]+"${rotate[@]}"} |
      tee "$STATE/init.out.tmp"; then
      rm -f "$STATE/init.out.tmp"
      die "generating the config failed (above); $(not_started)"
    fi
  else
    if ! dcrun init "${init[@]}" ${urlargs[@]+"${urlargs[@]}"} ${rotate[@]+"${rotate[@]}"} </dev/null |
      tee "$STATE/init.out.tmp"; then
      rm -f "$STATE/init.out.tmp"
      die "generating the config failed (above); $(not_started)"
    fi
  fi
  mv -f "$STATE/init.out.tmp" "$STATE/init.out"
}

# `quickstart init --team`: the operator's files on stdin (team_input).
generate_team() {
  local init=(quickstart init --team --conf /var/lib/lanternfish --port "$PORT" --disk-floor-gb "$FLOOR" --name "$NAME" --team-input -)
  [[ -z "$TRIAL" ]] || init+=(--trial-ends "$TRIAL")
  [[ -z "$GITLAB" ]] || init+=(--gitlab "$GITLAB")
  [[ -z "$BBC_WS" ]] || init+=(--bbc-workspace "$BBC_WS")
  [[ $ROTATE_CERT == 0 ]] || init+=(--rotate-cert)
  if ! team_input | dcrun init "${init[@]}" | tee "$STATE/init.out.tmp"; then
    rm -f "$STATE/init.out.tmp"
    die "generating the config failed (above); $(not_started)"
  fi
  mv -f "$STATE/init.out.tmp" "$STATE/init.out"
}

check_config() {
  say "== check-config"
  dcrun check </dev/null || die "check-config refused the generated config (above); $(not_started)"
}

container() { dc ps -a -q lanternfish 2>/dev/null | sed -n 1p; }

running() {
  local c
  c="$(container)"
  [[ -n "$c" ]] && [[ "$(docker inspect -f '{{.State.Running}}' "$c" 2>/dev/null)" == true ]]
}

# Start (or restart, so a new config or token is read) and wait.
bring_up() {
  local was=0
  running && was=1
  say "== starting"
  if [[ $TEAM == 1 ]]; then
    # shellcheck disable=SC2046
    dc up -d --no-build --pull never --remove-orphans --wait --wait-timeout 300 $(services) ||
      die "the containers did not start (above); see: $ME logs"
  else
    solo_compose_up
  fi
  if [[ $was == 1 ]]; then
    dc restart lanternfish || die "restarting the daemon failed; see: $ME logs"
  fi
  if [[ $TEAM == 1 ]]; then wait_team; else wait_listening; fi
}

# Solo `compose up`. A port held by another program is named (the address
# from the engine's message). When the [::1] publish was asked for and the
# start failed for another reason, [::1] is dropped only when the starts
# themselves show that it is what fails, whatever the engine's words: the
# same start works on 127.0.0.1 alone and then fails again with [::1].
# Only then is that kept (V6=off, said once; `up` tries [::1] again). Any
# other failure is reported as itself, and nothing is kept.
solo_compose_up() {
  local with=("${FILES[@]}")
  solo_up_once && return 0
  ((V6 == 1)) || die "the containers did not start (above); see: $ME logs"
  FILES=("${with[@]:0:${#with[@]}-2}")
  say "== starting on 127.0.0.1 alone, to see whether the [::1] publish is what failed"
  solo_up_once || die "the containers did not start, with or without [::1] (above); see: $ME logs"
  FILES=("${with[@]}")
  say "== that worked; starting with [::1] again"
  if solo_up_once; then
    say "the start with [::1] worked this time; the failure above was not the [::1] publish"
    return 0
  fi
  FILES=("${with[@]:0:${#with[@]}-2}")
  V6=0
  say "== starting on 127.0.0.1 alone"
  solo_up_once || die "the containers did not start (above); see: $ME logs"
  printf 'off\n' >"$STATE/v6"
  say "this Docker engine cannot publish on [::1]; the quick start listens on 127.0.0.1 only (use https://127.0.0.1:$PORT/, not localhost). $ME up tries [::1] again."
}

# One solo `compose up`: its messages shown, a held port named (that
# ends the script); the status is compose's.
solo_up_once() {
  local err="$STATE/up.err" rc=0
  # shellcheck disable=SC2046
  dc up -d --no-build --pull never --remove-orphans --wait --wait-timeout 300 $(services) 2>"$err" || rc=$?
  cat "$err" >&2
  # Docker's words for a held port: a program ("address already in use",
  # Desktop adding "ports are not available"), or another container
  # ("port is already allocated").
  if ((rc != 0)) && grep -qiE 'ports are not available|address already in use|port is already allocated' "$err"; then
    if grep -qE '\[::1\]|tcp6|::1:' "$err"; then
      rm -f "$err"
      port_held '[::1]'
    fi
    rm -f "$err"
    port_held 127.0.0.1
  fi
  rm -f "$err"
  return "$rc"
}

# --team: wait for the query listener only. Hosts sync in the background
# (a large GitLab's first round can take long); answers disclose what is
# not synced yet, and a member's results start after their first user
# round ("link pending" until then).
wait_team() {
  local c since logs deadline=$((SECONDS + WAIT_S))
  c="$(container)"
  [[ -n "$c" ]] || die "the daemon's container is missing"
  since="$(docker inspect -f '{{.State.StartedAt}}' "$c")"
  say "== waiting for the query listener (up to ${WAIT_S}s)"
  while :; do
    logs="$(docker logs --since "$since" "$c" 2>&1 || true)"
    if printf '%s\n' "$logs" | grep '"event":"listening"' | grep '"listener":"query"' >/dev/null; then
      return 0
    fi
    if [[ "$(docker inspect -f '{{.State.Running}}' "$c" 2>/dev/null)" != true ]]; then
      printf '%s\n' "$logs" | tail -20 | safe >&2
      die "the daemon stopped (log above)"
    fi
    ((SECONDS < deadline)) || die "the query listener did not start within ${WAIT_S}s; see: $ME logs"
    sleep 2
  done
}

# --team (A8): the daemon's log (stdin) as
# `host<TAB>identity<TAB>event<TAB>class<TAB>ts`, one line per host and
# credential role (`identity_role`, `-` for a line that names none) whose
# latest sync warning or error was not followed by an accepted credential
# check of that role, in first-seen order; empty fields are `-`. Credential
# checks are found by their event name (`*_credential_check`); an accepted
# one (any level: an expiry warning does not stop the token working)
# clears its role's problem and the host's problems that name no role.
# Only GitLab and Bitbucket Cloud log a credential check: a GitHub or Gitea
# (or other) host's problem stays shown, with its time, even after the host
# recovers. Only the event name, a class made
# of [a-z_] and the time are shown, never the error text (it can hold
# bytes the host sent). Only lines starting with `{` are read; a log with
# lines but none of them JSON (`log.format = "text"`) gives a lone `?`:
# the caller cannot tell (review round 1 M2, L6).
host_problems() {
  awk '
    function field(k,   p) {
      p = "\"" k "\":\"[^\"]*\""
      if (match($0, p)) return substr($0, RSTART + length(k) + 4, RLENGTH - length(k) - 5)
      return ""
    }
    function dash(v) { return v == "" ? "-" : v }
    NF == 0 { next }
    !/^\{/ { other = 1; next }
    {
      json = 1
      h = field("host")
      if (h == "") next
      ev = field("event"); lv = field("level")
      cc = (ev ~ /^[a-z]+_credential_check$/)
      if (!cc && field("role") != "sync") next
      ir = field("identity_role")
      if (ir !~ /^[a-z_]+$/) ir = ""
      k = h "\t" dash(ir)
      if (cc && /"accepted":true/) {
        delete prob[k]; delete prob[h "\t-"]
        next
      }
      if (lv == "warn" || lv == "error") {
        cls = field("reason")
        if (cls == "" && cc && /"accepted":false/) cls = "credential_rejected"
        if (cls !~ /^[a-z_]+$/) cls = ""
        if (!(k in seen)) { order[++n] = k; seen[k] = 1 }
        prob[k] = ev "\t" dash(cls) "\t" dash(field("ts"))
      }
    }
    END {
      if (other && !json) { print "?"; exit }
      for (i = 1; i <= n; i++) if (order[i] in prob) print order[i] "\t" prob[order[i]]
    }
  ' | safe
}

# --team (A8): what the hosts' sync has logged, for up and status.
hosts_status() {
  local probs h ir ev cls ts
  if [[ -z "$(container)" ]]; then
    say "hosts:    (the daemon is not running)"
    return 0
  fi
  probs="$(dc logs --no-color --no-log-prefix lanternfish 2>/dev/null | host_problems || true)"
  if [[ "$probs" == "?" ]]; then
    say "hosts:    cannot tell: the daemon's log is not JSON (log.format); read it: $ME logs"
    return 0
  fi
  if [[ -z "$probs" ]]; then
    say "hosts:    no host problem logged so far (the first rounds may still be running: $ME logs)"
    return 0
  fi
  say "hosts:    PROBLEM: the daemon could not use a host; until it can, members' answers"
  say "          from that host stay incomplete (perm_stale). Latest per host:"
  while IFS=$'\t' read -r h ir ev cls ts; do
    [[ "$ir" != - ]] || ir=""
    [[ "$cls" != - ]] || cls=""
    say "  $h${ir:+ ($ir token)}: $ev${cls:+ ($cls)} at $ts"
  done <<<"$probs"
  say "  details: $ME logs (the host's URL, the network from the container, --ca-file, the token)"
}

# --team (A8): give each host's first check a moment, so up itself reports
# a host it cannot reach. Stops at the first problem, once every host has
# logged a sync line, or after LF_HOST_WAIT_S seconds (default 60).
wait_hosts() {
  local deadline=$((SECONDS + ${LF_HOST_WAIT_S:-60})) logs all h
  say "== waiting for the hosts' first checks (up to ${LF_HOST_WAIT_S:-60}s)"
  while ((SECONDS < deadline)); do
    logs="$(dc logs --no-color --no-log-prefix lanternfish 2>/dev/null || true)"
    [[ -z "$(printf '%s\n' "$logs" | host_problems)" ]] || return 0
    all=1
    for h in ${HOSTS//,/ }; do
      printf '%s\n' "$logs" | grep '"role":"sync"' | grep -F "\"host\":\"$h\"" >/dev/null || all=0
    done
    [[ $all == 0 ]] || return 0
    sleep 2
  done
}

# Only printable ASCII (and tab, newline) from text that came from a
# repository, a URL, git's stderr or the daemon's log: everything else,
# C1 controls in UTF-8 included, becomes '?'.
safe() { LC_ALL=C tr -c '\t\n\040-\176' '?'; }

# The daemon's reconcile_failed lines (stdin) as `url<TAB>error`, one per
# repository in first-seen order with its latest error (JSON-escaped as
# logged, `\n` shown as a space, cut short), through safe.
fetch_failures() {
  awk '
    /"event":"reconcile_failed"/ {
      r = ""; e = ""
      if (match($0, /"repo":"([^"\\]|\\.)*"/)) r = substr($0, RSTART + 8, RLENGTH - 9)
      if (match($0, /"error":"([^"\\]|\\.)*"/)) e = substr($0, RSTART + 9, RLENGTH - 10)
      if (r == "") next
      gsub(/\\n/, " ", e)
      if (!(r in err)) ord[++n] = r
      err[r] = substr(e, 1, 240)
    }
    END { for (i = 1; i <= n; i++) print ord[i] "\t" err[ord[i]] }' | safe
}

# The daemon's startup_unserved or startup_stale lines (stdin; $1 names
# the event) as
# `url<TAB>repo<TAB>reason<TAB>error<TAB>this_start<TAB>next_try_s`, through
# safe. `error` is last_error, or the cause of a quarantine.
startup_list() {
  awk -v ev="\"event\":\"$1\"" '
    index($0, ev) {
      u = ""; r = ""; why = ""; e = ""; t = "true"; n = ""
      if (match($0, /"url":"([^"\\]|\\.)*"/)) u = substr($0, RSTART + 7, RLENGTH - 8)
      if (match($0, /"repo":"([^"\\]|\\.)*"/)) r = substr($0, RSTART + 8, RLENGTH - 9)
      if (match($0, /"reason":"([^"\\]|\\.)*"/)) why = substr($0, RSTART + 10, RLENGTH - 11)
      if (match($0, /"last_error":"([^"\\]|\\.)*"/)) e = substr($0, RSTART + 14, RLENGTH - 15)
      if (match($0, /"cause":"([^"\\]|\\.)*"/)) e = substr($0, RSTART + 9, RLENGTH - 10)
      if (match($0, /"this_start":false/)) t = "false"
      if (match($0, /"next_try_s":[0-9]+/)) n = substr($0, RSTART + 13, RLENGTH - 13)
      gsub(/\\n/, " ", e)
      print u "\t" r "\t" why "\t" substr(e, 1, 240) "\t" t "\t" n
    }' | safe
}

# A whole number field of one JSON log line.
num_field() { printf '%s\n' "$2" | sed -n "s/.*\"$1\":\([0-9][0-9]*\).*/\1/p"; }

# Each repository of $1 (startup_list lines) with its reason, indented by
# $3: this start's latest fetch error ($2, fetch_failures lines), else the
# daemon's stored one. A failure from before this start (the repository
# is inside its backoff and was not tried) says so, and when it is tried
# again. "Nothing to index" only when the daemon says a fetch worked and
# gave no ref (no_ref).
show_repos() {
  local u r why last ts nx e when
  while IFS="$(printf '\t')" read -r u r why last ts nx; do
    [[ -n "$u" ]] || continue
    e="$(printf '%s\n' "$2" | U="$u" awk -F '\t' '$1 == ENVIRON["U"] { print $2 }' | tail -1)"
    printf '%s%s  %s\n' "$3" "$r" "$u"
    case "$why" in
      no_ref)
        if [[ "$ts" == false ]]; then
          printf '%s    nothing to index as of its last fetch, before this start: no commits, or no branch or tag\n' "$3"
        else
          printf '%s    nothing to index: the fetch worked, but there are no commits, or no branch or tag\n' "$3"
        fi ;;
      not_fetched) printf '%s    not fetched yet\n' "$3" ;;
      fetched_not_indexed_yet) printf '%s    fetched, but after this index run began: the next index run adds it\n' "$3" ;;
      quarantined)
        printf '%s    quarantined: %s\n' "$3" "${last:-over the size cap}"
        printf '%s    to index it, use a full configuration with a larger [policy.budget] max_mirror_bytes;\n' "$3"
        printf '%s    to clear it, run up without this --url, then with it again\n' "$3" ;;
      *)
        if [[ -n "$e" ]]; then
          printf '%s    fetch failed: %s\n' "$3" "$e"
        elif [[ "$ts" == false ]]; then
          when="${nx:+within $((nx + 1)) s}"
          printf '%s    fetch failed before this start, not tried again yet (retried %s): %s\n' \
            "$3" "${when:-on its schedule}" "${last:-(no error text)}"
        else
          printf '%s    fetch failed: %s\n' "$3" "${last:-(no error text)}"
        fi ;;
    esac
  done <<<"$1"
}

# Refuse an `up` that serves nothing, with a headline that follows the
# reasons the daemon gave ($1, startup_list lines; $2, this start's
# fetch_failures lines, used only if the daemon gave none).
nothing_served() {
  local f q z p
  read -r f q z p <<<"$(printf '%s\n' "$1" | awk -F '\t' '
    $1 == "" { next }
    $3 == "quarantined" { q++; next }
    $3 == "no_ref" { z++; next }
    $3 == "fetched_not_indexed_yet" { p++; next }
    { f++ }
    END { print f + 0, q + 0, z + 0, p + 0 }')"
  if ((f + q + z + p == 0)) && [[ -n "$2" ]]; then f=1; fi
  local kept="The containers were stopped; the data and the token are kept"
  # Solo: the sign-in token is new at every start.
  [[ "${TEAM:-0}" == 1 ]] || kept="The containers were stopped; the data is kept"
  if ((q == 0 && z == 0 && p == 0)); then
    die "no configured repository could be fetched (above), so nothing is searchable. $kept. Check the --url or --repos values and that the repositories are reachable, then run up again"
  elif ((f == 0 && z == 0 && p == 0)); then
    die "every configured repository is quarantined (above): each is over the size cap for one repository and is not indexed partially, so nothing is searchable. $kept"
  elif ((f == 0 && q == 0 && p == 0)); then
    die "none of the configured repositories has anything to index (above; a repository with no commits is not indexed). $kept"
  elif ((f == 0 && q == 0 && z == 0)); then
    die "the configured repositories were fetched after this start's index run began, so nothing is searchable yet (above). $kept. Run up again"
  fi
  local parts=""
  ((f == 0)) || parts="$parts; $f could not be fetched (check the values and that they are reachable)"
  ((q == 0)) || parts="$parts; $q quarantined (over the size cap for one repository)"
  ((z == 0)) || parts="$parts; $z have nothing to index (no commits, or no branch or tag)"
  ((p == 0)) || parts="$parts; $p were fetched after the index run began (run up again)"
  die "nothing is searchable for this configuration (each repository's reason is above): ${parts#; }. $kept"
}

# Wait until this start serves its configuration, and say what it serves.
# The query listener's `listening` (it carries the generation) is not
# enough: on a restart over an existing index it comes at once, from the
# old generation, before any fetch. The daemon logs `startup_indexed` once
# every host finished its first round since this start and an index run
# began after it (run.rs report_startup), with `startup_unserved` before
# it for each configured repository that has no served ref. So `up` waits
# for both, since the container last started, and stops early on a fatal
# event. Then:
#   - nothing served (every configured repository unserved, or refs 0):
#     each is printed with its reason, the containers are stopped, exit
#     non-zero, no token banner;
#   - some unserved: each is named NOT INDEXED with its reason and `up`
#     goes on; the banner says how many are indexed;
#   - served only from the previous index while this start's fetch
#     failed (startup_stale): each is named STALE with its error, and
#     counted apart; a repository whose last fetch had failed is retried
#     at every start (sync.rs), so its reason is this start's;
#   - a repository of an earlier configuration still served is named.
# The daemon names none of these on the search page (visibility.rs
# discloses sync_error only for a repository with a served ref).
MISSING=0 STALE=0 CONFIGURED="" INDEXED=""
wait_listening() {
  local c since logs line ready fails uns stl k n x st refs gen
  local deadline=$((SECONDS + WAIT_S)) next=$((SECONDS + 15))
  rm -f "$STATE/empty"
  c="$(container)"
  [[ -n "$c" ]] || die "the daemon's container is missing"
  since="$(docker inspect -f '{{.State.StartedAt}}' "$c")"
  say "== waiting until this start's repositories are indexed (up to ${WAIT_S}s; the search answers 'not ready' or from the previous index until then)"
  while :; do
    logs="$(docker logs --since "$since" "$c" 2>&1 || true)"
    line="$(printf '%s\n' "$logs" | grep '"event":"listening"' | grep '"listener":"query"' | tail -1 || true)"
    ready="$(printf '%s\n' "$logs" | grep '"event":"startup_indexed"' | tail -1 || true)"
    if [[ -n "$line" && -n "$ready" ]]; then
      fails="$(printf '%s\n' "$logs" | fetch_failures)"
      uns="$(printf '%s\n' "$logs" | startup_list startup_unserved)"
      stl="$(printf '%s\n' "$logs" | startup_list startup_stale)"
      n="$(num_field configured "$ready")" k="$(num_field unserved "$ready")"
      x="$(num_field unconfigured_served "$ready")" refs="$(num_field refs "$ready")"
      gen="$(num_field generation "$ready")" st="$(num_field stale "$ready")"
      [[ "$st" =~ ^[0-9]+$ ]] || st=0
      [[ "$n" =~ ^[0-9]+$ && "$k" =~ ^[0-9]+$ && "$refs" =~ ^[0-9]+$ ]] || die "cannot read the daemon's startup_indexed event; see: $ME logs"
      CONFIGURED=$n INDEXED=$((n - k)) MISSING=$k STALE=$st
      if ((refs == 0 || (n > 0 && k >= n))); then
        dc stop >/dev/null 2>&1 || true
        say "nothing is indexed for this configuration: $k of $n repositories have nothing served:" >&2
        show_repos "$uns" "$fails" "  " >&2
        nothing_served "$uns" "$fails"
      fi
      if ((st > 0)); then
        say "ready: \"generation\":${gen:-?}; indexed: $INDEXED of $n configured repositories ($st of them only from the previous index: their last fetch failed)"
      else
        say "ready: \"generation\":${gen:-?}; indexed: $INDEXED of $n configured repositories"
      fi
      if ((k > 0)); then
        say "   NOT INDEXED: $k of $n repositories have nothing served and are missing from the search"
        say "   (the search page does not list them); a failed fetch is retried on a 10-300 s backoff:"
        show_repos "$uns" "$fails" "     "
      fi
      if ((st > 0)); then
        say "   STALE: $st repositories are served from the previous index; their last fetch failed"
        say "   (the search page marks them sync_error); retried on a 10-300 s backoff:"
        show_repos "$stl" "$fails" "     "
      fi
      if [[ "$x" =~ ^[1-9] ]]; then
        say "   $x repositories from an earlier configuration are still served (see: $ME logs, startup_unconfigured_served)"
      fi
      return 0
    fi
    line="$(printf '%s\n' "$logs" | grep -E '"event":"(disk_floor|index_failed)"' | tail -1 | safe || true)"
    [[ -z "$line" ]] || die "the daemon cannot build the index: $line"
    if [[ "$(docker inspect -f '{{.State.Running}}' "$c" 2>/dev/null)" != true ]]; then
      printf '%s\n' "$logs" | tail -20 | safe >&2
      die "the daemon stopped (log above)"
    fi
    if ((SECONDS >= deadline)); then
      fails="$(printf '%s\n' "$logs" | fetch_failures)"
      if [[ -n "$fails" ]]; then
        printf '%s\n' "$fails" | awk -F '\t' '{ print "  " $1 "\n      fetch failed: " $2 }' >&2
        die "this start's repositories were not indexed within ${WAIT_S}s, and these fetches failed (above); see: $ME logs"
      fi
      die "this start's repositories were not indexed within ${WAIT_S}s; see: $ME logs (raise LF_WAIT_S for large repositories)"
    fi
    if ((SECONDS >= next)); then
      say "   still indexing ($((SECONDS - deadline + WAIT_S))s)"
      next=$((SECONDS + 15))
    fi
    sleep 2
  done
}

read_token() {
  volume_exists conf || die "no sign-in token yet: run $ME up first"
  local t
  t="$(dcrun token </dev/null | tr -d '\r')" || die "could not read the sign-in token"
  [[ "$t" =~ ^[A-Za-z0-9_-]{43}$ ]] || die "the stored sign-in token is malformed; run $ME rotate-token"
  printf '%s' "$t"
}

# lfrg's config directory, as lfrg finds it: $XDG_CONFIG_HOME/lanternfish,
# else $HOME/.config/lanternfish.
cfg_dir() {
  if [[ -n "${XDG_CONFIG_HOME:-}" ]]; then printf '%s/lanternfish' "$XDG_CONFIG_HOME"; else printf '%s/.config/lanternfish' "$HOME"; fi
}

# This project's own lfrg config home: lfrg run with XDG_CONFIG_HOME set
# to it reads <it>/lanternfish/client.toml, which names this quick start
# only. Used when lfrg's own client.toml is the user's, or when several
# quick starts share this machine.
project_cfg_home() { printf '%s/quickstart-%s' "$(cfg_dir)" "$PROJECT"; }

# First words of the client.toml this script writes: how it knows it is its own.
client_mark() { printf '%s' "# written by lanternfish quickstart.sh"; }
CLIENT_NOTE="" CLIENT_XDG=""
# Whether the last banner printed the paste lines (0: an lfrg was refused).
PASTE_LINE=1

# The pin of the quick start's certificate, from init's last `configured:`
# line (never from the network), or empty.
solo_pin() {
  grep '^configured: ' "$STATE/init.out" 2>/dev/null | tail -1 |
    sed -n 's/.*; certificate: [a-z]* \(sha256\/[0-9a-f]\{64\}\)$/\1/p' || true
}

# Make $1 a directory that only this user can use: made if missing (0700),
# never through a link, owned by the user, mode 0700 after chmod.
# Otherwise refuse: lfrg's token file goes in it.
private_dir() {
  local d="$1" m
  [[ -L "$d" ]] && die "$d is not a private directory of yours (it is a link); fix its owner and mode, then run again"
  mkdir -p "$d" 2>/dev/null || die "cannot make $d; fix its owner and mode, then run again"
  chmod 0700 "$d" 2>/dev/null || die "$d is not a private directory of yours (chmod 0700 failed); fix its owner and mode, then run again"
  m="$(ls -ldn "$d" 2>/dev/null | awk 'NR == 1 { print substr($1, 1, 10) " " $3 }')"
  [[ "$m" == "drwx------ $(id -u)" ]] ||
    die "$d is not a private directory of yours (${m:-unreadable}); fix its owner and mode, then run again"
}

# Write $1 (content on stdin) as a 0600 file, through a temporary file in
# the same directory.
write_private() {
  local f="$1" tmp="$1.tmp"
  rm -f "$tmp"
  cat >"$tmp" && chmod 0600 "$tmp" && mv -f "$tmp" "$f" || { rm -f "$tmp"; die "could not write $f"; }
}

# lfrg's files for this quick start, written before the daemon (re)starts
# so a running `lfrg mcp` finds the new token at its first 401: the token
# file (the token, then the line that binds it to this server and its
# certificate: a pinned config refuses an unbound one) and a client.toml
# that pins the certificate. client.toml holds only server, token_file and
# pin (lfrg refuses keys it does not know). The token never goes in
# client.toml. lfrg's own client.toml is written only when it is absent or
# this script's; this project's own config home (project_cfg_home) always.
# $1 token, $2 pin. Sets CLIENT_NOTE and, when the per-project form is the
# one to use, CLIENT_XDG.
write_client_config() {
  local token="$1" pin="$2" dir tf toml own server="https://127.0.0.1:$PORT"
  [[ "$pin" =~ ^sha256/[0-9a-f]{64}$ ]] || die "init did not name the certificate's pin; see $STATE/init.out"
  dir="$(cfg_dir)"
  tf="$dir/quickstart-$PROJECT.token"
  toml="$dir/client.toml"
  own="$(project_cfg_home)/lanternfish"
  CLIENT_NOTE="" CLIENT_XDG=""
  if [[ "$dir" == *[\"\\[:cntrl:]]* ]]; then
    die "lfrg's config directory ($dir) holds a quote, backslash or control character, so its client.toml cannot name the token file; set XDG_CONFIG_HOME to a plain path"
  fi
  private_dir "$dir"
  private_dir "$(project_cfg_home)"
  private_dir "$own"
  printf '%s\n# lfrg setup: server=%s pin=%s\n' "$token" "$server" "$pin" | write_private "$tf"
  client_toml "$server" "$tf" "$pin" | write_private "$own/client.toml"
  if [[ ! -e "$toml" && ! -L "$toml" ]] || [[ -f "$toml" && ! -L "$toml" && "$(head -1 "$toml" 2>/dev/null)" == "$(client_mark)"* ]]; then
    client_toml "$server" "$tf" "$pin" | write_private "$toml"
    CLIENT_NOTE="lfrg:     configured ($toml, pinned)"
    [[ "$(projects)" -le 1 ]] || CLIENT_XDG="$(project_cfg_home)"
  else
    CLIENT_NOTE="lfrg:     $toml is yours and was left alone; this quick start's own
            lfrg config is $own/client.toml (the lines to paste use it)"
    CLIENT_XDG="$(project_cfg_home)"
  fi
}

# client.toml for this quick start: $1 server, $2 token file, $3 pin.
client_toml() {
  printf '%s (project %s); `quickstart.sh destroy` removes it\n' "$(client_mark)" "$PROJECT"
  printf 'server = "%s"\n' "$1"
  printf 'token_file = "%s"\n' "$2"
  printf 'pin = "%s"\n' "$3"
}

# How many quick starts this state directory holds (directories with kept
# arguments).
projects() {
  local n=0 a
  for a in "${STATE%/*}"/*/args; do [[ -f "$a" ]] && n=$((n + 1)); done
  printf '%s' "$n"
}

# `destroy`: remove this project's token file and own config home and, if
# this script wrote it for this project, client.toml, then lfrg's config
# directory if that leaves it empty. Another client.toml is never touched.
remove_client_config() {
  local dir toml own
  dir="$(cfg_dir)"
  toml="$dir/client.toml"
  own="$(project_cfg_home)"
  rm -f "$dir/quickstart-$PROJECT.token" "$dir/quickstart-$PROJECT.token.tmp" \
    "$own/lanternfish/client.toml" "$own/lanternfish/client.toml.tmp"
  rmdir "$own/lanternfish" "$own" 2>/dev/null || true
  if [[ -f "$toml" && "$(head -1 "$toml" 2>/dev/null)" == "$(client_mark) (project $PROJECT);"* ]]; then
    rm -f "$toml"
  fi
  # The directory goes too when nothing is left in it (never recursive).
  rmdir "$dir" 2>/dev/null || true
}

# Why $1 (a file or a directory) may not be trusted to hold the lfrg this
# names; nothing when it may. It must be owned by the user or root and, by
# its mode bits, not be writable by others, nor by a group other than
# root's, the user's own private group or, on macOS, admin (the
# installer's rule for docker; access control lists are not read).
trust_problem() {
  local m g o upg=""
  [[ "$(id -gn 2>/dev/null)" != "$(id -un 2>/dev/null)" ]] || upg="$(id -g 2>/dev/null || true)"
  m="$(ls -lLdn "$1" 2>/dev/null | awk 'NR == 1 { print $3 " " substr($1, 6, 1) substr($1, 9, 1) " " $4 }')"
  [[ -n "$m" ]] || { echo "cannot be read"; return 0; }
  o="${m%% *}"
  m="${m#* }"
  g="${m#* }"
  if [[ "$o" != 0 && "$o" != "$(id -u 2>/dev/null)" ]]; then
    echo "is owned by uid $o, not by you or root"
    return 0
  fi
  case "$m" in
    "-- "[0-9]*) ;;
    "w- "[0-9]*)
      [[ "$g" == 0 || ( "$g" == 80 && "$(uname -s)" == Darwin ) || ( -n "$upg" && "$g" == "$upg" ) ]] ||
        echo "can be written by its group (gid $g)"
      ;;
    ?w" "*) echo "can be written by others" ;;
    *) echo "has permissions that cannot be read" ;;
  esac
  return 0
}

not_writable_by_others() { [[ -z "$(trust_problem "$1")" ]]; }

# $1 as lfrg: an absolute path to an executable file, it and its
# directory owned by the user or root and not writable by others.
lfrg_ok() {
  [[ "$1" == /* && "$1" != *[[:cntrl:]]* && -f "$1" && -x "$1" ]] || return 1
  local d="${1%/*}"
  not_writable_by_others "$1" && not_writable_by_others "${d:-/}"
}

# Whether chmod go-w on $1 is the user's to run: $1 is the user's own
# (by ls, as trust_problem reads it) and not a sticky shared directory.
own_not_shared() {
  [[ "$(ls -lLdn "$1" 2>/dev/null | awk 'NR == 1 { print $3 }')" == "$(id -u 2>/dev/null)" && ! -k "$1" ]]
}

# The first lfrg find_lfrg would have taken but the rule above refused,
# as two lines: what and why, then what to do. Nothing when there is none.
lfrg_refusal() {
  local p d old_ifs="$IFS" c=() why
  [[ -z "${LF_LFRG:-}" ]] || c+=("$LF_LFRG")
  IFS=:
  set -f
  for d in $PATH; do [[ "$d" != /* ]] || c+=("${d%/}/lfrg"); done
  set +f
  IFS="$old_ifs"
  c+=("$HOME/.local/bin/lfrg")
  for p in "${c[@]}"; do
    [[ "$p" == /* && "$p" != *[[:cntrl:]]* && -f "$p" && -x "$p" ]] || continue
    d="${p%/*}"
    d="${d:-/}"
    why="$(trust_problem "$p")"
    if [[ -n "$why" ]]; then
      printf '%s %s\n' "$p" "$why"
    else
      why="$(trust_problem "$d")"
      [[ -n "$why" ]] || continue
      printf '%s (its directory %s) %s\n' "$p" "$d" "$why"
      p="$d"
    fi
    if [[ "$why" == "can be written"* ]] && own_not_shared "$p"; then
      printf 'chmod go-w %s\n' "$(shq "$p")"
    else
      printf 'use an lfrg that you or root own, in a directory only you or root can write (LF_LFRG names it)\n'
    fi
    return 0
  done
  return 0
}

# The lfrg the banner names (M2): LF_LFRG if set, else the first lfrg in an
# absolute directory of PATH, else ~/.local/bin/lfrg; each only if
# lfrg_ok. A relative PATH entry (./lfrg) is skipped. The path is shown as
# found, not resolved: Claude Code's PATH may lack its directory. Empty if
# none.
find_lfrg() {
  local p d old_ifs="$IFS"
  if [[ -n "${LF_LFRG:-}" ]] && lfrg_ok "$LF_LFRG"; then printf '%s' "$LF_LFRG"; return 0; fi
  IFS=:
  set -f
  for d in $PATH; do
    [[ "$d" == /* ]] || continue
    p="${d%/}/lfrg"
    if lfrg_ok "$p"; then IFS="$old_ifs"; set +f; printf '%s' "$p"; return 0; fi
  done
  set +f
  IFS="$old_ifs"
  p="$HOME/.local/bin/lfrg"
  if lfrg_ok "$p"; then printf '%s' "$p"; fi
  return 0
}

# A word for a line the user pastes: as is when it is plain, else quoted.
shq() {
  if [[ "$1" =~ ^[A-Za-z0-9_./:=@%+,-]+$ ]]; then printf '%s' "$1"; else printf '%q' "$1"; fi
}

# The lines a user pastes: the `claude mcp add` line, through lfrg (which
# pins the certificate before it sends the token), and the check. $1 the
# lfrg path (empty: not found), $2 the project's own config home when the
# per-project form is needed (empty: the plain form), $3 (with $1 empty)
# lfrg_refusal's lines, when an lfrg was found but refused. Each paste line
# is a single line at two spaces. With an lfrg refused there is no paste
# line: the name lfrg alone could run the refused one (Claude Code looks it
# up in its own PATH). rotate-token prints the line once that is fixed.
agent_lines() {
  local lfrg env="" name=lanternfish
  if [[ -z "$1" && -n "${3:-}" ]]; then
    printf '            No line to paste yet. lfrg was not used: %s\n' "${3%%$'\n'*}"
    printf '            lfrg must be owned by you or root, in a directory only you or root\n'
    printf '            can write (operator guide §1.0), and the name lfrg alone could run\n'
    printf '            this one. What to do:\n'
    printf '              %s\n' "${3#*$'\n'}"
    printf '            Then run %s rotate-token: it prints the line to paste (and a\n' "$ME"
    printf '            new sign-in token, which signs browsers out).\n'
    return 0
  fi
  lfrg="$(shq "${1:-lfrg}")"
  if [[ -n "$2" ]]; then
    env="XDG_CONFIG_HOME=$(shq "$2")"
    name="lanternfish-$PROJECT"
    printf '  claude mcp add --env %s --transport stdio %s -- %s mcp\n' "$env" "$name" "$lfrg"
    printf '            check:  %s %s whoami\n' "$env" "$lfrg"
  else
    printf '  claude mcp add %s -- %s mcp\n' "$name" "$lfrg"
    printf '            check:  %s whoami\n' "$lfrg"
  fi
  if [[ -z "$1" ]]; then
    printf '            lfrg is not installed: the site installer puts it in ~/.local/bin;\n            then use its absolute path in the line above\n'
  fi
  return 0
}

# On macOS, the line that names lfrg open: the same lfrg as the paste
# line, so none when no lfrg was found or the one found was refused. $1 the
# lfrg path (empty: none), $2 the project's own config home (empty: none).
# The https address stays the other way in.
open_lines() {
  [[ -n "$1" && "$(uname -s 2>/dev/null)" == Darwin ]] || return 0
  local cmd
  cmd="$(shq "$1") open"
  [[ -z "$2" ]] || cmd="XDG_CONFIG_HOME=$(shq "$2") $cmd"
  printf '  browser:  %s\n' "$cmd"
  printf '            opens lanternfish in your browser, signed in: no certificate\n'
  printf '            warning, no token to paste. Or open the address below.\n'
}

banner() {
  local token="$1" pin="$2" last s url="https://127.0.0.1:$PORT" where="" skipnote="" missing="" agents addrs=127.0.0.1
  [[ $V6 != 1 ]] || addrs='127.0.0.1 and [::1]'
  local found refused="" opener ns
  found="$(find_lfrg)"
  [[ -n "$found" ]] || refused="$(lfrg_refusal)"
  PASTE_LINE=1
  [[ -n "$found" || -z "$refused" ]] || PASTE_LINE=0
  agents="$(agent_lines "$found" "$CLIENT_XDG" "$refused")"
  opener="$(open_lines "$found" "$CLIENT_XDG")"
  [[ -z "$opener" ]] || opener="$opener"$'\n'
  last="$(tail -1 "$STATE/init.out" 2>/dev/null || true)"
  s="$(printf '%s\n' "$last" | sed -n 's/.*; skipped: \([0-9]*\);.*/\1/p')"
  ns="$(printf '%s\n' "$last" | sed -n 's/.*; not searched: \([0-9]*\);.*/\1/p')"
  [[ -z "$REPOS" ]] || where=" from $REPOS"
  [[ ${#URLS[@]} -eq 0 ]] || where="$where (${#URLS[@]} by URL)"
  [[ "${s:-0}" == 0 ]] || skipnote=" (listed above; again: $ME status)"
  [[ "${ns:-0}" == 0 ]] || skipnote="$skipnote
            $ns of them may hide a repository: every answer says it is
            incomplete (setup_skipped) until they are fixed and up runs again."
  ((MISSING == 0)) || missing="
  NOT INDEXED: $MISSING (listed above), missing from the search."
  ((STALE == 0)) || missing="$missing
  STALE:    $STALE (listed above), served from the previous index; their last fetch failed."
  cat <<EOF

lanternfish quick start (single-user evaluation mode)

${opener}  open:     $url/
  certificate: $pin
            Your browser warns about this quick start's own certificate:
            compare this fingerprint on the warning page. lfrg pins it.
  sign in:  paste this token into the sign-in form (a new one at every start):
            $token
            (print it again: $ME token)
  agents:   add lanternfish to Claude Code through lfrg, which checks the
            certificate before it sends the token:
$agents
  ${CLIENT_NOTE:-lfrg:     not configured}

  indexed:  ${INDEXED:-?} of ${CONFIGURED:-?} configured repositories$where; committed history only (a checked-out commit only when a local branch or tag points at it)
  skipped:  ${s:-?}$skipnote$missing
  This was checked once, when the daemon started. A fetch that fails later
  is in: $ME logs (reconcile_failed); the search page names a repository
  whose fetch fails only if it was indexed before.

This is a single-user evaluation mode.
It listens on this machine's loopback only ($addrs), serves
TLS with its own certificate, uses one static sign-in token (a new one
at every start), and grants every configured repository to that token.
Do not publish the port to a network. For a team: sign-in
through your identity provider (OIDC), permissions synced from your code
host, and your own config. See
$(guide) §1.5 "From the quick start to a deployment".
EOF
}

# Whether this solo quick start was set up by an earlier version of this
# script, before it served TLS: its kept init output names no certificate.
from_before_tls() {
  [[ -f "$STATE/init.out" ]] || return 1
  ! grep '^configured: ' "$STATE/init.out" | tail -1 | grep '; certificate: ' >/dev/null
}

# The `up` command that sets this quick start up again, from the kept
# arguments, every word shell-quoted: LF_PROJECT and LF_STATE_DIR when they
# are not the defaults, and the kept URLs in a file in the state directory.
rebuilt_up() {
  local w=() u
  [[ "$PROJECT" == lanternfish-quickstart ]] || w+=("LF_PROJECT=$(shq "$PROJECT")")
  [[ -z "${LF_STATE_DIR:-}" ]] || w+=("LF_STATE_DIR=$(shq "$LF_STATE_DIR")")
  w+=("$(shq "$ME")" up)
  [[ -z "$REPOS" ]] || w+=(--repos "$(shq "$REPOS")")
  if [[ ${#URLS[@]} -gt 0 ]]; then
    for u in "${URLS[@]}"; do printf '%s\n' "$u"; done | write_private "$STATE/urls"
    w+=(--url-file "$(shq "$STATE/urls")")
  fi
  w+=(--port "$PORT" --memory "$(shq "$MEMORY")" --disk-floor-gb "$FLOOR")
  printf '%s' "${w[*]}"
}

# The text for a quick start set up before TLS (start, rotate-token,
# status).
before_tls_text() {
  local cmd
  cmd="$(rebuilt_up)"
  cat <<EOF
This quick start was set up by an older quickstart.sh: it must be set up
again once; its data is kept. Run (after building or loading this version's
image, if you run from a checkout):
  $cmd
EOF
}

# `start` and `rotate-token` on a quick start set up before TLS: refuse,
# start nothing, print the command that sets it up again.
refuse_before_tls() {
  from_before_tls || return 0
  before_tls_text >&2
  exit 1
}

# Whether init's last run made a new certificate: new, kept or empty.
cert_word() {
  grep '^configured: ' "$STATE/init.out" 2>/dev/null | tail -1 |
    sed -n 's/.*; certificate: \([a-z]*\) sha256\/[0-9a-f]\{64\}$/\1/p' || true
}

# After init: say so when this up moved a quick start set up before TLS
# over to it ($2 = 1), or when init renewed the certificate of a quick
# start that had one ($1, the pin before).
after_init_notes() {
  local before="$1" moved="$2" line="the 'claude mcp add' line above."
  [[ "$PASTE_LINE" == 1 ]] || line="the 'claude mcp add' line that
$ME rotate-token prints once lfrg can be used (see agents: above)."
  if [[ "$moved" == 1 ]]; then
    cat <<EOF

This quick start now serves https with its own certificate, and the sign-in
token has changed (it changes at every start from now on). Claude Code still
holds the old token, which no longer works: in each project where you added
lanternfish ('claude mcp list' there shows it), run 'claude mcp remove
lanternfish', then add it once with $line
Browsers: open https://127.0.0.1:$PORT/ and sign in with the token above.
If you exported LANTERNFISH_TOKEN or LANTERNFISH_TOKEN_FILE for this quick
start, unset them: lfrg reads its own files.
EOF
  elif [[ -n "$before" && "$(cert_word)" == new ]]; then
    say "the certificate was renewed (new fingerprint $(solo_pin)): restart your Claude Code"
    say "sessions and any other agent that uses lfrg; browsers warn again."
  fi
  return 0
}

# A solo start of the daemon after the checks: init with a new sign-in
# token (and a certificate renewed near its end), check-config, lfrg's
# files, then the containers. Sets TOK, PIN and PIN_BEFORE (the pin init
# had named before).
TOK="" PIN_BEFORE=""
solo_start() {
  PIN_BEFORE="$(solo_pin)"
  generate --rotate-token
  check_config
  TOK="$(read_token)"
  PIN="$(solo_pin)"
  write_client_config "$TOK" "$PIN"
  bring_up
}

# --team: what init printed (its last `configured:` line).
team_read_summary() {
  local last
  last="$(grep '^configured: team evaluation' "$STATE/init.out" 2>/dev/null | tail -1 | safe || true)"
  PIN="$(printf '%s\n' "$last" | sed -n 's/.*certificate: [a-z]* \(sha256\/[0-9a-f]\{64\}\)$/\1/p')"
  TRIAL="$(printf '%s\n' "$last" | sed -n 's/.*; trial ends \([0-9-]*\);.*/\1/p')"
  HOSTS="$(printf '%s\n' "$last" | sed -n 's/.*; hosts: \([^;]*\);.*/\1/p')"
}

team_banner() {
  local h login_host="" bbc=0 bbc_lines=""
  for h in ${HOSTS//,/ }; do
    if [[ $h == bbc ]]; then bbc=1; elif [[ -z "$login_host" ]]; then login_host="$h"; fi
  done
  if [[ $bbc == 1 ]]; then
    bbc_lines="  Bitbucket Cloud has no login lookup: find the member's uuid, then link it
  (the host is asked by uuid and you confirm):
    $ME principal lookup bbc --workspace ${BBC_WS:-<workspace>} --filter <name>
    $ME principal add me --link bbc=<uuid>
"
  fi
  cat <<EOF

lanternfish quick start (team evaluation mode)

  open:     https://$NAME:$PORT/  (published on $PUBLISH:$PORT; TLS with this
            quick start's own certificate, valid 825 days)
  certificate: ${PIN:-?}
            Browsers warn about a self-signed certificate: compare this
            fingerprint on the warning page. lfrg pins it for members.
  trial ends: ${TRIAL:-?} (every member token expires by then; at most 90 days)
  hosts:    ${HOSTS:-?} (syncing in the background: see $ME logs)

  Nobody can sign in yet: there is no shared token. Enroll each member,
  yourself first, by their login on a host. The host is asked what that
  login is; you compare the login it shows and confirm with y:
    $ME principal add me --login ${login_host:-gitlab}=<your login>
$bbc_lines  It prints one line, the member bundle (a secret, shown once): send it to
  that member over a channel you trust. The member runs
    lfrg setup -        (and pastes the whole line: it stays out of shell history)
    claude mcp add lanternfish -- lfrg mcp
  Never set NODE_TLS_REJECT_UNAUTHORIZED=0, and never point NODE_EXTRA_CA_CERTS
  or SSL_CERT_FILE at this certificate: lfrg pins it for this server only.

  Then: $ME principal list | lookup | rotate NAME | extend --all --until DATE | revoke NAME
  (a revoke takes effect at the member's next request). See $(guide)
  §4.1.1 "Enrolled principals". This is an evaluation, not a deployment
  (§1.5): a member's results follow their own host account's access.
EOF
}

# `principal …` (team): the daemon's own CLI in the running container,
# through `exec -T` (no TTY, so stdout carries the member bundle only and
# stderr the notes; exec output never reaches the container log).
cmd_principal() {
  load_state
  setup_compose
  [[ $TEAM == 1 ]] || die "principal: this quick start was not made with up --team"
  [[ $# -ge 1 ]] || die "principal: give a subcommand: add, lookup, list, rotate, extend or revoke"
  local sub="$1"
  shift
  case "$sub" in
    add|lookup|list|rotate|extend|revoke) ;;
    *) die "principal: unknown subcommand (add, lookup, list, rotate, extend or revoke)" ;;
  esac
  running || die "principal: the daemon is not running; start it first: $ME start"
  dc exec -T lanternfish lanternfish-daemon principal "$sub" --config /etc/lanternfish/lanternfish.toml "$@"
}

# `fingerprint`: the certificate's pin (team: for `lfrg setup --repin`).
cmd_fingerprint() {
  load_state
  preflight_docker
  setup_compose
  if [[ $TEAM == 1 ]]; then
    volume_exists conf || die "no certificate yet: run $ME up --team first"
  else
    volume_exists conf || die "no certificate yet: run $ME up first"
  fi
  dcrun token quickstart fingerprint --conf /etc/lanternfish </dev/null
}

# ------------------------------------------------------------- commands

cmd_up() {
  parse_up "$@"
  preflight_docker
  note_image
  [[ $TEAM == 1 ]] || image_gate "Use this version's image: build it from a checkout (scripts/release.sh --image) or with the site installer's --try, or unset LF_IMAGE to use its default; nothing was written"
  if [[ $TEAM == 1 ]]; then
    compose_override_ok
    team_publish
  fi
  # A refused up puts the earlier arguments back (review LOW-1), so start
  # and status never use a NAME or PUBLISH that init or check-config
  # refused. A first up keeps its own: destroy and status need them.
  rm -f "$STATE/args.prev"
  if [[ -f "$STATE/args" ]]; then cp -p "$STATE/args" "$STATE/args.prev"; fi
  save_state
  # up decides [::1] anew (solo_compose_up): a kept off goes.
  [[ $TEAM == 1 ]] || rm -f "$STATE/v6"
  # The trap is cleared below once the checks pass, so reaching it with status 0
  # is an abort: bash 3.2 reports 0 after a set -u abort, so refuse to exit 0.
  trap 'rc=$?; [[ ! -f "$STATE/args.prev" ]] || mv -f "$STATE/args.prev" "$STATE/args"; exit $(( rc ? rc : 2 ))' EXIT
  setup_compose
  preflight_port
  preflight_disk
  if [[ $TEAM == 1 ]]; then
    generate
    check_config
    trap - EXIT
    rm -f "$STATE/args.prev"
    bring_up
    team_read_summary
    wait_hosts
    team_banner
    hosts_status
    return 0
  fi
  local before moved=0
  before="$(solo_pin)"
  ! from_before_tls || moved=1
  generate --rotate-token
  check_config
  trap - EXIT
  rm -f "$STATE/args.prev"
  TOK="$(read_token)"
  PIN="$(solo_pin)"
  write_client_config "$TOK" "$PIN"
  bring_up
  banner "$TOK" "$PIN"
  after_init_notes "$before" "$moved"
}

cmd_rotate_token() {
  load_state
  [[ $TEAM == 0 ]] || die "rotate-token: a team quick start has no shared token; each member has their own (a lost or leaked one: $ME principal rotate NAME)"
  refuse_before_tls
  preflight_docker
  image_gate "Set it up again with this version's image: $ME up with the same arguments; nothing was changed"
  setup_compose
  solo_start
  say "The old token no longer works; UI sessions opened with it were signed out."
  banner "$TOK" "$PIN"
  after_init_notes "$PIN_BEFORE" 0
}

cmd_token() {
  load_state
  [[ $TEAM == 0 ]] || die "token: a team quick start has no shared token; each member has their own (a lost one: $ME principal rotate NAME)"
  preflight_docker
  setup_compose
  local tok
  tok="$(read_token)"
  printf '%s\n' "$tok"
}

# A solo quick start's certificate near its end: init's last run named the
# end in Unix seconds (`certificate ends: <date> (unix <s>)`); a warning
# when fewer than 30 days are left. init renews such a certificate, and a
# stopped quick start's start runs init.
cert_end_warning() {
  local end left days
  end="$(grep '^certificate ends: ' "$STATE/init.out" 2>/dev/null | tail -1 |
    sed -n 's/^certificate ends: .* (unix \([0-9]\{1,12\}\))$/\1/p' || true)"
  [[ -n "$end" ]] || return 0
  left=$((10#$end - $(date +%s)))
  if ((left <= 0)); then
    say "warning: the certificate has ended: run $ME stop, then $ME start, to renew it"
  elif ((left < 30 * 86400)); then
    days=$((left / 86400))
    case $days in
      0) days="less than a day" ;;
      1) days="1 day" ;;
      *) days="$days days" ;;
    esac
    say "warning: the certificate ends in $days: run $ME stop, then $ME start, to renew it"
  fi
}

cmd_status() {
  load_state
  setup_compose
  say "project:  $PROJECT ($(guide) §1.0)"
  if [[ $TEAM == 1 ]]; then
    say "url:      https://$NAME:$PORT/ (published on $PUBLISH:$PORT)"
  elif from_before_tls; then
    say "url:      http://127.0.0.1:$PORT/"
    before_tls_text
  else
    say "url:      https://127.0.0.1:$PORT/ (certificate $(solo_pin))"
    cert_end_warning
  fi
  say "image:    $IMAGE"
  [[ -z "$REPOS" ]] || say "repos:    $REPOS"
  [[ ${#URLS[@]} -eq 0 ]] || say "urls:     ${#URLS[@]}"
  if [[ -f "$STATE/init.out" ]]; then
    say "last generated config:"
    # init's lines are already escaped; printable ASCII only regardless.
    # Whether the certificate was new or kept is a fact of that run only
    # (P11): status shows the pin.
    safe <"$STATE/init.out" |
      sed -e 's/; certificate: new /; certificate: /' -e 's/; certificate: kept /; certificate: /' -e 's/^/  /'
  fi
  [[ $TEAM == 0 ]] || hosts_status
  dc ps -a
}

cmd_logs() {
  load_state
  setup_compose
  # shellcheck disable=SC2046
  dc logs "$@" $(services | grep -v '^net$')
}

cmd_stop() {
  load_state
  setup_compose
  dc stop
}

# Team: start the containers as they are. Solo: a running quick start is
# left as it is; a stopped one gets a new sign-in token (init), lfrg's
# files, then its containers.
cmd_start() {
  load_state
  [[ $TEAM == 1 ]] || refuse_before_tls
  preflight_docker
  setup_compose
  volume_exists conf || die "nothing to start: run $ME up first"
  if [[ $TEAM == 1 ]]; then
    compose_override_ok
    running || preflight_port
    bring_up
    say "open https://$NAME:$PORT/ (members: $ME principal list)"
    return 0
  fi
  if running; then
    say "the quick start is running (https://127.0.0.1:$PORT/); nothing changed"
    return 0
  fi
  image_gate "Set it up again with this version's image: $ME up with the same arguments; nothing was started"
  preflight_port
  solo_start
  say "open https://127.0.0.1:$PORT/ (certificate $PIN)"
  say "the sign-in token is new at every start: $ME token prints it"
  after_init_notes "$PIN_BEFORE" 0
}

cmd_down() {
  load_state
  setup_compose
  dc down --remove-orphans
  if [[ $TEAM == 1 ]]; then
    say "containers removed; the data and the token are kept (start again: $ME up with the same arguments)"
  else
    say "containers removed; the data is kept (start again: $ME up with the same arguments; the sign-in token is new at every start)"
  fi
}

cmd_destroy() {
  local yes=0
  [[ "${1:-}" == --yes ]] && yes=1
  if [[ $yes != 1 ]]; then
    [[ -t 0 ]] || die "destroy removes the index and the token; pass --yes"
    printf 'Remove the quick start %s, its index and its token? [y/N] ' "$PROJECT"
    local a
    read -r a
    [[ "$a" == y || "$a" == Y ]] || die "not removed"
  fi
  if [[ -f "$STATE/args" ]] && (load_state) >/dev/null 2>&1; then
    load_state
  else
    # No usable arguments kept (none, or refused, such as a credential an
    # older script kept): placeholders are enough to remove by project
    # name, and the directory goes below all the same.
    REPOS="" RUID="" RGID="" URLS=() TEAM=0
    IMAGE="${LF_IMAGE:-lanternfish/daemon:none}"
  fi
  setup_compose
  dc down --volumes --remove-orphans
  rm -rf "$STATE"
  # The quick start's own state directory goes too once no project is left
  # in it (never recursive); one the user named with LF_STATE_DIR stays.
  if [[ -z "${LF_STATE_DIR:-}" && "${STATE%/*}" == */lanternfish-quickstart ]]; then
    rmdir "${STATE%/*}" 2>/dev/null || true
  fi
  if [[ $TEAM == 1 ]]; then
    # A team quick start writes no lfrg config here (P7); members' own lfrg
    # setups stay theirs, and their tokens no longer work.
    say "removed: containers, network, the conf and data volumes (every enrolled member, the certificate and the keys), and $STATE"
  else
    remove_client_config
    say "removed: containers, network, the conf and data volumes, $STATE, and lfrg's token file for this project"
  fi
}

[[ $# -ge 1 ]] || usage
cmd="$1"
shift
case "$cmd" in
  up) cmd_up "$@" ;;
  token) cmd_token ;;
  rotate-token) cmd_rotate_token ;;
  status) cmd_status ;;
  logs) cmd_logs "$@" ;;
  stop) cmd_stop ;;
  start) cmd_start ;;
  down) cmd_down ;;
  destroy) cmd_destroy "$@" ;;
  principal) cmd_principal "$@" ;;
  fingerprint) cmd_fingerprint ;;
  -h|--help|help) show_help ;;
  *) die "unknown command '$cmd' (commands: $COMMANDS)" ;;
esac
