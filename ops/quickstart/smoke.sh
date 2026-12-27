#!/usr/bin/env bash
# Quick-start end-to-end smoke (design notes, not published), for a
# developer box with Docker (Docker Desktop or Linux):
#
#   ops/quickstart/smoke.sh [--image lanternfish/daemon:TAG] [--team]
#
# --team runs the team evaluation smoke instead (design notes, not published;
# slice 3; listed after the solo steps below).
#
# Skips (exit 0, one line `SKIP: <reason>`) when docker or the compose
# plugin is missing, the engine is unreachable, or free space under $HOME
# is under LF_SMOKE_MIN_FREE_GB (default 30, the floor for an image build).
# Otherwise, as compose project lf-install (or $LF_SMOKE_PROJECT):
#  1. start the guard (below); build lanternfish/daemon:install-smoke
#     unless --image names one (LF_SMOKE_PROJECT=name changes the project
#     and the built tag; a built tag already present is refused, never
#     overwritten);
#  2. fixtures in a 0700 temp dir (make_fixtures.sh, a working copy whose
#     own config hides a branch and HEAD from fetches, a repository with no
#     commits, an ordinary folder's symlinks, plain directory and linked
#     worktree);
#     `docker compose config -q` on the three compose files;
#  3. quickstart.sh up --repos; the skipped list names only the symlink out
#     of the folder, and answers are complete (MCP, lfrg, /api/search, the
#     page); at "down and up", a .git file, a shallow and a partial clone
#     and a name with a space are named with remedies (which name the
#     folder's host path) and every answer is incomplete (setup_skipped),
#     while a recursive clone's submodule and a clone nested in a working
#     copy are indexed and searched; `--help` exits 0; the banner names https://127.0.0.1:<port>/,
#     the certificate's pin (the one served, and `fingerprint`'s) and one
#     `claude mcp add lanternfish -- <lfrg> mcp` line, and no http, Bearer
#     or curl line; plain http to the port gets no HTTP answer; MCP
#     initialize, tools/list and tools/call over https, and through
#     `lfrg mcp` as an agent does them (R125, the "first 15 minutes" of
#     the evaluator review); `lfrg whoami` and a search with no
#     environment variables work from the pinned client.toml and the bound
#     0600 token file `up` wrote; the whole journey is under 15 minutes.
#     Needs lfrg (on PATH or LF_SMOKE_LFRG);
#  4. sign in, search (polled until every repository with commits answers),
#     the hidden branch's marker is found, open a file; a wrong token is
#     401. Tokens reach curl on stdin only;
#  4a. on macOS, lfrg open: the banner names `<lfrg> open`; `lfrg open
#     --no-browser` prints a start link; curl, as the browser, follows it
#     (a 303 with the cookie), gets the signed-in search page through it,
#     and no byte curl received holds the token (step 6 goes on with it);
#  5. exposure: only 127.0.0.1 and, where the host has ::1, [::1] are
#     published (serving the same certificate), or the [::1] fallback note
#     was printed (the case is recorded); from another container on the
#     project network the git sidecar, the ops listener and 9418 do not
#     answer; secrets: conf modes, no token in docker inspect or the logs;
#  6. stop, then a program with another certificate on the port: lfrg
#     whoami and lfrg mcp refuse it and it reads no request; start while it
#     holds the port fails with the held-port text; then start: a new
#     token (the old one 401), search answers, generation not lower; start
#     again changes nothing; on macOS the running lfrg open serves the next
#     page signed in with the new token, then ends on Ctrl-C (SIGINT),
#     signed out;
#  7. rotate-token: old token 401, new one works, and a new commit is
#     fetched through the sidecar after the daemon's restart;
#  8. down and up: a new token, data kept;
#  9. fetch failures: --repos, then only an unreachable https:// URL
#     without a destroy (refused: nothing served for this configuration),
#     the same again at once (retried, refused with the fetch error), then
#     --repos, then --repos plus that URL (goes on, names it NOT INDEXED,
#     the others answer), stop and start (the same, with the fetch error);
#     then that URL alone on a first start (refused). A refusal stops the
#     containers and prints no token;
# 10. destroy: no volume left (named or anonymous), the token file,
#     client.toml and the project's own lfrg config gone; then the guard: nothing of the smoke's left (the
#     built tag removed), nothing that was there before gone, no pull.
# --team (R124 slice 3), as compose project lf-team (or $LF_SMOKE_PROJECT),
# with no code host reachable (--gitlab https://gitlab.invalid: .invalid
# never resolves, so no host is ever called):
#  T1. up --team --name 127.0.0.1: the SAN, public_url and allowed_hosts
#      agree; --publish defaulted to 127.0.0.1; `ports: !override` left one
#      published port; the sync token reached init through `run -T` stdin
#      and is in the conf volume, not in the config;
#  T2. principal add prints exactly one `lfrg setup '…'` line whose pin is
#      the served certificate's (`fingerprint`);
#  T3. lfrg setup - in a clean HOME refuses a wrong pin (nothing written)
#      and accepts the whole printed line (review M-1); lfrg then answers;
#  T4. `lfrg hello` shows only the member's repositories: needs a host
#      fixture (LF_SMOKE_TEAM_GITLAB, not built yet): SKIP, recorded;
#  T0. a solo up on the same project first (refused over an unreachable
#      URL, after init wrote the solo conf); T1's up --team over it makes
#      a new certificate and ops token and leaves no sign-in token;
#  T8. stop and start: the member's lfrg whoami works before and after,
#      and the certificate is the same;
#  T5. a UI session signed in with the member's token is dropped by
#      revoke, and the next lfrg call exits 2;
#  T6. the member token is in no `docker compose logs`, docker inspect,
#      state directory or config file except lfrg's 0600 token file;
#  T7. up --team without --name, and with --repos, is refused.
# Needs lfrg on PATH or LF_SMOKE_LFRG for T3-T5.
#
# The guard (ops/quickstart/smoke_guard.py, tested by smoke-guard-test.sh).
# The Docker engine is shared with other projects, so the guard does not
# fail on every change. It lists every container, image, volume and network
# before and after, and records the Docker event stream in between. It
# fails when anything of the smoke's is left: labelled or named for the
# project, labelled with this run's id (every direct `docker run` carries
# lanternfish.smoke.run), a volume one of those containers mounted (the
# mount event ties an anonymous volume to the smoke), or the built tag. It
# fails when an object that was there before is gone or a tag moved, when a
# lanternfish/* image or an image a container of ours ran is pulled, when a
# container of ours ran an image not present before, and when the event
# stream is missing, stopped, or (in a run that finished) shows no
# container of the smoke's. Other differences are NOTE lines.
# Blind spots: a container, volume or network labelled as another
# project's (com.docker.compose.project or a *.project label, not
# lanternfish*) that is removed with a destroy event is only a NOTE, since
# other projects' CI comes and goes on the same engine and the smoke
# removes only by its own project, run label, network name and built tag;
# a pull of an image that no container of ours runs is only a NOTE; the
# anonymous volume of a container of ours that was created but never
# started has no mount event, so it is not tied to the smoke (every
# container here starts); base images the build pulls are not checked (the
# build may use the network); events in the last second before the stream
# stops can be missed (none matter: mounts and pulls come before the
# removals); a mount event the engine drops, or a stream that records
# nothing in a run that failed before any container started (none started,
# so none leaked), leaves an anonymous volume untied: a NOTE. An unlabelled
# object that its owner removes during the run fails the guard: rerun.
# It refuses to start (exit 2, before any change) for a project named
# lanternfish-quickstart*, or one that already has a container, volume or
# network labelled or named for it: its cleanup would remove them.
#
# It prints RECORD lines for the status doc: time to the first `listening`,
# what the sidecar sees as owner of the mounted files, the compose version,
# whether `compose run --pull` is accepted, and the network's gateway mode.
#
# Network: localhost and the project's Docker network only, apart from the
# image build itself (base image pull, cargo fetch, apt-get).
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/../.." && pwd -P)"
cd "$ROOT"

IMAGE="" BUILT=0 TEAM_SMOKE=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --image) [[ $# -ge 2 ]] || { echo "smoke.sh: --image needs a tag" >&2; exit 2; }; IMAGE="$2"; shift ;;
    --team) TEAM_SMOKE=1 ;;
    -h|--help) awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"; exit 0 ;;
    *) echo "smoke.sh: unknown argument $1" >&2; exit 2 ;;
  esac
  shift
done

skip() { echo "SKIP: $*"; finished=1; exit 0; }
command -v docker >/dev/null 2>&1 || skip "docker is not installed"
docker compose version >/dev/null 2>&1 || skip "the docker compose plugin is not installed"
docker version --format '{{.Server.Version}}' >/dev/null 2>&1 || skip "the Docker engine is not reachable"
MIN_GB="${LF_SMOKE_MIN_FREE_GB:-30}"
[[ "$MIN_GB" =~ ^[0-9]+$ ]] || { echo "smoke.sh: LF_SMOKE_MIN_FREE_GB must be a number" >&2; exit 2; }
FREE_KB="$(df -Pk "$HOME" | awk 'NR == 2 {print $4}')"
FREE_GB=$((FREE_KB / 1024 / 1024))
((FREE_GB >= MIN_GB)) || skip "free space under \$HOME is ${FREE_GB} GB, under the ${MIN_GB} GB floor (df -Pk $HOME)"

if [[ $TEAM_SMOKE == 1 ]]; then P="${LF_SMOKE_PROJECT:-lf-team}"; else P="${LF_SMOKE_PROJECT:-lf-install}"; fi
[[ "$P" =~ ^[a-z0-9][a-z0-9_-]*$ ]] || { echo "smoke.sh: LF_SMOKE_PROJECT must be lowercase letters, digits, '-' and '_'" >&2; exit 2; }
# The cleanup destroys the project: never the quick start's own.
case "$P" in lanternfish-quickstart*)
  echo "smoke.sh: refusing project $P: lanternfish-quickstart* is the quick start's own project, which the smoke's cleanup would destroy" >&2
  exit 2 ;;
esac
T_JOURNEY=$SECONDS
if [[ -z "$IMAGE" ]]; then
  # The built tag is named for the project when LF_SMOKE_PROJECT changes it, so
  # two smoke runs never share (and one never removes) the other's image.
  if [[ "$P" == lf-install ]]; then IMAGE="lanternfish/daemon:install-smoke"; else IMAGE="lanternfish/daemon:$P"; fi
  BUILT=1
fi
case "$IMAGE" in lanternfish/*) ;; *) echo "smoke.sh: only lanternfish/* images" >&2; exit 2 ;; esac
if [[ $BUILT == 1 ]] && docker image inspect "$IMAGE" >/dev/null 2>&1; then
  echo "smoke.sh: $IMAGE is already present; the smoke builds and then removes that tag, so it will not overwrite it." >&2
  echo "smoke.sh: remove it if an earlier smoke left it, or set LF_SMOKE_PROJECT." >&2
  exit 2
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/lf-install-smoke.XXXXXX")"
chmod 0700 "$WORK"
QS=(/bin/bash "$ROOT/ops/quickstart/quickstart.sh")
# `up` writes lfrg's client.toml and token file: into the work dir, never the
# user's own ~/.config.
export LF_PROJECT="$P" LF_STATE_DIR="$WORK/state" LF_IMAGE="$IMAGE" LF_WAIT_S=600 XDG_CONFIG_HOME="$WORK/cfg"

# ---- the guard (see the header). A run id labels every direct `docker run`.
RUN_ID="$P-$$-$(date +%s)"
RUNL=(--label "lanternfish.smoke.run=$RUN_ID")
G="$WORK/guard"
GUARD=(python3 -I "$ROOT/ops/quickstart/smoke_guard.py")
GARGS=(--dir "$G" --project "$P" --image "$IMAGE" --built "$BUILT" --run "$RUN_ID")
snapshot() { # DIR: every Docker object; a failed listing leaves no file, and the guard then fails
  mkdir -p "$1"
  docker ps -a --no-trunc --format '{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.State}}\t{{.Labels}}' >"$1/containers.tmp" &&
    docker images --no-trunc --format '{{.ID}}\t{{.Repository}}:{{.Tag}}' >"$1/images.tmp" &&
    docker volume ls --format '{{.Name}}\t{{.Labels}}' >"$1/volumes.tmp" &&
    docker network ls --no-trunc --format '{{.ID}}\t{{.Name}}\t{{.Labels}}' >"$1/networks.tmp" || return 1
  local f
  for f in containers images volumes networks; do mv "$1/$f.tmp" "$1/$f"; done
}
# The anonymous volumes a container of ours mounted that still exist.
anon_left() {
  local vs v
  vs="$("${GUARD[@]}" our-volumes "${GARGS[@]}")" || fail "the guard's event stream is missing"
  for v in $vs; do
    if docker volume inspect "$v" >/dev/null 2>&1; then echo "$v"; fi
  done
}
# Refuse, before anything changes and before the cleanup trap exists, when
# the project already has objects: the cleanup would remove them, and they
# may be a real quick start and its data.
snapshot "$WORK/pre" || { rm -rf "$WORK"; echo "smoke.sh: could not list the Docker objects" >&2; exit 1; }
rc=0
FOUND="$("${GUARD[@]}" ours --snap "$WORK/pre" "${GARGS[@]}")" || rc=$?
if [[ $rc != 0 ]]; then
  rm -rf "$WORK"
  echo "smoke.sh: refusing to start: compose project $P already has Docker objects, which the smoke's cleanup would remove:" >&2
  sed 's/^/  /' <<<"$FOUND" >&2
  echo "smoke.sh: if an earlier smoke left them, remove them yourself; otherwise set LF_SMOKE_PROJECT to a project that has none." >&2
  exit 2
fi
RECORDS=()
record() { RECORDS+=("$*"); echo "RECORD: $*"; }

# bash 3.2 (macOS /bin/bash) enters an EXIT trap with $?=0 after a set -u abort and exits 0;
# `finished` is set as the last line of the normal path so the trap can tell.
finished=0 STARTED=0
# Runs COMMAND with the ids read from stdin, and not at all when there are
# none: GNU xargs would run it once with no arguments, BSD's would not.
remove_listed() { # COMMAND...
  local ids
  ids="$(cat)"
  # Not a here-string: bash 3.2 writes those to a file, and the disk may be full.
  [[ -z "$ids" ]] || printf '%s\n' "$ids" | xargs "$@"
}
cleanup() {
  local rc=$?
  set +e
  if [[ -n "${OPEN_PID:-}" ]]; then kill "$OPEN_PID" 2>/dev/null; wait "$OPEN_PID" 2>/dev/null; fi
  if [[ $rc -ne 0 ]]; then
    echo "--- daemon log (last 40 lines) ---" >&2
    dcp logs --no-log-prefix --tail 40 lanternfish >&2 2>/dev/null
  fi
  "${QS[@]}" destroy --yes >/dev/null 2>&1
  # Belt and braces: anything still labelled with our project.
  docker ps -aq --filter "label=com.docker.compose.project=$P" | remove_listed docker rm -f -v >/dev/null 2>&1
  docker ps -aq --filter "label=lanternfish.smoke.run=$RUN_ID" | remove_listed docker rm -f -v >/dev/null 2>&1
  docker volume ls -q --filter "label=com.docker.compose.project=$P" | remove_listed docker volume rm >/dev/null 2>&1
  docker network ls -q --filter "label=com.docker.compose.project=$P" | remove_listed docker network rm >/dev/null 2>&1
  if [[ $BUILT == 1 ]]; then docker image rm "$IMAGE" >/dev/null 2>&1; fi
  local changed=0
  if [[ -n "${EV_PID:-}" ]]; then
    snapshot "$G/after"
    sleep 1
    if ! kill -0 "$EV_PID" 2>/dev/null; then
      echo "smoke.sh: GUARD: the Docker event stream stopped early: $(head -c 300 "$G/events.err" 2>/dev/null)" >&2
      changed=1
    fi
    kill "$EV_PID" 2>/dev/null
    wait "$EV_PID" 2>/dev/null
    # A run that got as far as starting containers: its stream must show them.
    "${GUARD[@]}" check "${GARGS[@]}" --min-ours "$([[ $finished == 1 || $STARTED == 1 ]] && echo 1 || echo 0)" >"$G/out" 2>&1 || changed=1
    grep '^NOTE' "$G/out"
    grep -v '^NOTE' "$G/out" >&2
  else
    echo "smoke.sh: GUARD: not started" >&2
    changed=1
  fi
  rm -rf "$WORK"
  if [[ $rc -eq 0 && $changed -ne 0 ]]; then rc=1; fi
  if [[ $rc -eq 0 && $finished != 1 ]]; then rc=2; fi
  local r
  for r in ${RECORDS[@]+"${RECORDS[@]}"}; do echo "RECORD: $r"; done
  if [[ $rc -eq 0 ]]; then echo "smoke.sh: PASS"; else echo "smoke.sh: FAIL" >&2; fi
  exit $rc
}
trap cleanup EXIT
mkdir -p "$G"
# The engine replays only its last 256 events, and other projects' health
# checks fill those in minutes, so the stream is recorded live from here.
docker events --since "$(date +%s)" --format '{{json .}}' \
  --filter type=container --filter type=volume --filter type=image --filter type=network \
  --filter event=create --filter event=destroy --filter event=mount --filter event=connect \
  --filter event=pull --filter event=tag --filter event=untag --filter event=delete \
  >"$G/events" 2>"$G/events.err" &
EV_PID=$!
snapshot "$G/before" || { echo "smoke.sh: GUARD: could not list the Docker objects" >&2; exit 1; }

fail() { echo "smoke.sh: $*" >&2; exit 1; }
step() { echo "== $*"; }
dc() { docker compose -p "$P" "$@"; }
# The running project, with the same files and variables quickstart.sh uses.
dcp() {
  if [[ $TEAM_SMOKE == 1 ]]; then
    LF_PORT="$PORT" LF_PUBLISH=127.0.0.1 \
      docker compose -p "$P" -f "$ROOT/ops/quickstart/compose.yaml" -f "$ROOT/ops/quickstart/compose.team.yaml" "$@"
    return
  fi
  LF_PORT="$PORT" LF_REPOS="$REPOS" LF_UID="$(id -u)" LF_GID="$(id -g)" \
    docker compose -p "$P" -f "$ROOT/ops/quickstart/compose.yaml" -f "$ROOT/ops/quickstart/compose.repos.yaml" "$@"
}
PORT=8765 REPOS="$WORK"

record "compose: $(docker compose version --short 2>/dev/null)"
if docker compose run --help 2>/dev/null | grep -e '--pull' >/dev/null; then
  record "compose run --pull: accepted (in run --help)"
else
  record "compose run --pull: not offered; quickstart.sh relies on pull_policy: never"
fi

# The build's version: the workspace's, marked -dirty (not a release); the
# archive step in the build refuses anything but x.y.z[-dirty]. The tag
# stays this smoke's own.
LF_VERSION="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)-dirty"
if [[ $BUILT == 1 ]]; then
  step "build $IMAGE"
  docker buildx build -f ops/release/Dockerfile \
    --build-arg "SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)" \
    --build-arg "LANTERNFISH_GIT_COMMIT=$(git rev-parse HEAD)" \
    --build-arg "LF_VERSION=$LF_VERSION" \
    --load -t "$IMAGE" . >"$WORK/build.log" 2>&1 || { tail -40 "$WORK/build.log" >&2; fail "image build failed"; }
fi
docker image inspect "$IMAGE" >/dev/null 2>&1 || fail "$IMAGE is not present"
# From here on containers start (the guard then needs to see them in its stream).
STARTED=1

LFRG="${LF_SMOKE_LFRG:-$(command -v lfrg || true)}"
[[ -n "$LFRG" && -x "$LFRG" ]] || fail "the smoke needs lfrg (on PATH or LF_SMOKE_LFRG)"
LFRG="$(cd "$(dirname "$LFRG")" && pwd -P)/$(basename "$LFRG")"
# The banner names this lfrg (quickstart.sh's LF_LFRG).
export LF_LFRG="$LFRG"

# The sha256 pin of the certificate served on $1:$2.
served_pin() {
  python3 -I -c '
import hashlib, ssl, sys
pem = ssl.get_server_certificate((sys.argv[1], int(sys.argv[2])))
print("sha256/" + hashlib.sha256(ssl.PEM_cert_to_DER_cert(pem)).hexdigest())' "$1" "$2"
}
# Whether this host has the IPv6 loopback ::1.
host_has_v6() {
  if command -v ip >/dev/null 2>&1; then ip -6 addr show dev lo 2>/dev/null | grep 'inet6 ::1/128' >/dev/null
  else ifconfig lo0 2>/dev/null | grep 'inet6 ::1 ' >/dev/null; fi
}

# ---------------------------------------------------------------- --team
team_smoke() {
  local p
  port_open() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }
  PORT=""
  for p in $(seq 18900 18999); do
    if ! port_open "$p"; then PORT="$p"; break; fi
  done
  [[ -n "$PORT" ]] || fail "no free port in 18900-18999"
  local URL="https://127.0.0.1:$PORT"
  local LFRG="${LF_SMOKE_LFRG:-$(command -v lfrg || true)}"
  [[ -n "$LFRG" && -x "$LFRG" ]] || fail "--team needs lfrg (on PATH or LF_SMOKE_LFRG)"
  printf 'glpat-smoke-sync-token-0123456789\n' >"$WORK/gl.token"

  step "T7: --team without --name, and with --repos, is refused"
  if "${QS[@]}" up --team --gitlab https://gitlab.invalid --sync-token-file "$WORK/gl.token" >"$WORK/t7.out" 2>&1; then fail "up --team without --name went on"; fi
  grep -q -- '--name' "$WORK/t7.out" || fail "up --team without --name: no reason"
  mkdir -p "$WORK/repos"
  if "${QS[@]}" up --team --name 127.0.0.1 --repos "$WORK/repos" --gitlab https://gitlab.invalid --sync-token-file "$WORK/gl.token" >"$WORK/t7b.out" 2>&1; then fail "up --team --repos went on"; fi
  grep -q -- '--repos' "$WORK/t7b.out" || fail "up --team --repos: no reason"
  ! grep -q 'glpat-' "$WORK/t7.out" "$WORK/t7b.out" || fail "a refusal printed the sync token"
  echo "ok  refused"

  step "T0: a solo quick start on this project first"
  # Over an unreachable URL: init writes the solo conf (certificate, sign-in
  # and ops tokens), then up refuses an index that serves nothing.
  if "${QS[@]}" up --url https://127.0.0.1:9/none.git --port "$PORT" >"$WORK/t0.out" 2>&1; then
    cat "$WORK/t0.out"; fail "the solo up over an unreachable URL went on"
  fi
  local SOLOPIN SOLOOPS
  SOLOPIN="$(sed -n 's/.*; certificate: new \(sha256\/[0-9a-f]\{64\}\)$/\1/p' "$WORK/t0.out" | sed -n 1p)"
  [[ -n "$SOLOPIN" ]] || { cat "$WORK/t0.out"; fail "the solo up made no certificate"; }
  SOLOOPS="$(docker run --rm "${RUNL[@]}" --network none --user 10001:10001 --read-only --tmpfs /var/lib/lanternfish \
    -v "${P}_conf:/c:ro" --entrypoint /bin/cat "$IMAGE" /c/secrets/ops.token)"
  [[ ${#SOLOOPS} -eq 43 ]] || fail "the solo conf has no ops token"
  echo "ok  solo conf in place ($SOLOPIN)"

  step "T1: up --team --name 127.0.0.1 (port $PORT)"
  "${QS[@]}" up --team --name 127.0.0.1 --port "$PORT" \
    --gitlab https://gitlab.invalid --sync-token-file "$WORK/gl.token" | tee "$WORK/up.out"
  grep -q "^  open:     $URL/  (published on 127.0.0.1:$PORT;" "$WORK/up.out" || fail "the banner does not name $URL/ published on 127.0.0.1"
  grep -q 'warning:.*loopback' "$WORK/up.out" || fail "no loopback warning for --name 127.0.0.1"
  local PIN
  PIN="$(sed -n 's/^  certificate: \(sha256\/[0-9a-f]\{64\}\)$/\1/p' "$WORK/up.out")"
  [[ -n "$PIN" ]] || fail "no pin in the banner"
  [[ "$("${QS[@]}" fingerprint)" == "$PIN" ]] || fail "fingerprint does not print the banner's pin"
  ! grep -q 'glpat-' "$WORK/up.out" || fail "up printed the sync token"
  # Solo to team: nothing of the solo sign-in is kept.
  [[ "$PIN" != "$SOLOPIN" ]] || fail "--team kept the solo certificate"
  local SECRETS_LS TEAMOPS
  SECRETS_LS="$(docker run --rm "${RUNL[@]}" --network none --user 10001:10001 --read-only --tmpfs /var/lib/lanternfish \
    -v "${P}_conf:/c:ro" --entrypoint /bin/ls "$IMAGE" /c/secrets)"
  ! grep -qx 'signin.token' <<<"$SECRETS_LS" || fail "--team kept the solo sign-in token"
  TEAMOPS="$(docker run --rm "${RUNL[@]}" --network none --user 10001:10001 --read-only --tmpfs /var/lib/lanternfish \
    -v "${P}_conf:/c:ro" --entrypoint /bin/cat "$IMAGE" /c/secrets/ops.token)"
  [[ "$TEAMOPS" != "$SOLOOPS" ]] || fail "--team kept the solo ops token"
  record "team: up --team over a solo quick start made a new certificate and ops token; no sign-in token left"
  local CONF
  CONF="$(docker run --rm "${RUNL[@]}" --network none --user 10001:10001 --read-only --tmpfs /var/lib/lanternfish \
    -v "${P}_conf:/c:ro" --entrypoint /bin/cat "$IMAGE" /c/lanternfish.toml)"
  grep -qF "public_url = \"$URL\"" <<<"$CONF" || fail "public_url is not $URL"
  grep -qF 'allowed_hosts = ["127.0.0.1"]' <<<"$CONF" || fail "allowed_hosts is not [127.0.0.1]"
  grep -qF 'transport = "tls"' <<<"$CONF" || fail "transport is not tls"
  grep -qF 'base_url = "https://gitlab.invalid"' <<<"$CONF" || fail "no --gitlab host in the config"
  ! grep -q 'glpat-' <<<"$CONF" || fail "the sync token is in the config"
  local GLT
  GLT="$(docker run --rm "${RUNL[@]}" --network none --user 10001:10001 --read-only --tmpfs /var/lib/lanternfish \
    -v "${P}_conf:/c:ro" --entrypoint /bin/cat "$IMAGE" /c/secrets/gitlab.token)"
  [[ "$GLT" == glpat-smoke-sync-token-0123456789 ]] || fail "the sync token did not reach init through run -T stdin"
  record "team: --sync-token-file reached quickstart init through 'compose run -T' stdin (in the conf volume, 0600)"
  local NETC BINDS
  NETC="$(dcp ps -q net)"
  BINDS="$(docker inspect -f '{{json .NetworkSettings.Ports}}' "$NETC")"
  python3 -I -c '
import json, sys
ports = json.loads(sys.argv[1])
b = [x for v in ports.values() if v for x in v]
assert [(x["HostIp"], x["HostPort"]) for x in b] == [("127.0.0.1", sys.argv[2])], ports
' "$BINDS" "$PORT" || fail "ports: !override did not leave exactly 127.0.0.1:$PORT: $BINDS"
  record "team: compose $(docker compose version --short) honoured ports: !override (one binding, 127.0.0.1:$PORT)"
  echo "ok  SAN/public_url/allowed_hosts agree; one published port; token through stdin"

  step "T2: principal add prints one lfrg setup line"
  "${QS[@]}" principal add jane --link gitlab=42 --no-host-check >"$WORK/add.out" 2>"$WORK/add.err" ||
    { cat "$WORK/add.err"; fail "principal add jane"; }
  [[ "$(wc -l <"$WORK/add.out" | tr -d ' ')" == 1 ]] || fail "principal add printed more than one stdout line"
  local LINE TOKEN
  LINE="$(cat "$WORK/add.out")"
  [[ "$LINE" =~ ^lfrg\ setup\ \'lfe1:127\.0\.0\.1:$PORT:sha256/[0-9a-f]{64}:lfe_[A-Za-z0-9_-]{43}\'$ ]] || fail "principal add: not one lfrg setup line"
  [[ "$LINE" == *":$PIN:"* ]] || fail "the bundle's pin is not the served certificate's"
  TOKEN="${LINE##*:}" TOKEN="${TOKEN%\'}"
  ! grep -qF "$TOKEN" "$WORK/add.err" || fail "the token is on stderr"
  grep -q 'whole line' "$WORK/add.err" || fail "the note does not say to paste the whole line"
  "${QS[@]}" principal add me --link gitlab=17 --no-host-check >"$WORK/add-me.out" 2>/dev/null || fail "principal add me"
  echo "ok  one line; the served pin"

  step "T3: lfrg setup - in a clean HOME"
  local JH="$WORK/jane"
  mkdir -m 0700 "$JH"
  member() { env -i PATH="$PATH" HOME="$JH" LC_ALL=C "$LFRG" "$@"; }
  local WRONG="${PIN:0:7}$( [[ "${PIN:7:1}" == 0 ]] && echo 1 || echo 0 )${PIN:8}"
  if sed "s|$PIN|$WRONG|" "$WORK/add.out" | member setup - >"$WORK/s1.out" 2>&1; then fail "lfrg setup accepted a wrong pin"; fi
  [[ ! -e "$JH/.config/lanternfish/client.toml" ]] || fail "a refused setup wrote client.toml"
  ! grep -qF "$TOKEN" "$WORK/s1.out" || fail "the refusal printed the token"
  member setup - <"$WORK/add.out" >"$WORK/s2.out" 2>&1 || { cat "$WORK/s2.out"; fail "lfrg setup - refused the whole printed line"; }
  grep -q 'claude mcp add lanternfish -- lfrg mcp' "$WORK/s2.out" || fail "setup did not print the agent line"
  ! grep -qF "$TOKEN" "$WORK/s2.out" || fail "setup printed the token"
  local rc=0
  member hello >"$WORK/hello.out" 2>&1 || rc=$?
  [[ $rc != 2 ]] || { cat "$WORK/hello.out"; fail "lfrg hello after setup exits 2"; }
  record "team: lfrg setup - accepted the whole printed line in a clean HOME; a wrong pin was refused; lfrg hello exit $rc"
  echo "ok  wrong pin refused; the printed line accepted"

  step "T8: stop and start keep the members and the certificate"
  member whoami >"$WORK/tw1.out" 2>&1 || { cat "$WORK/tw1.out"; fail "the member's lfrg whoami before stop"; }
  "${QS[@]}" stop
  "${QS[@]}" start | tee "$WORK/tstart.out"
  grep -qF "open $URL/ (members:" "$WORK/tstart.out" || fail "team start did not name $URL"
  [[ "$("${QS[@]}" fingerprint)" == "$PIN" ]] || fail "the certificate changed across stop and start"
  [[ "$(served_pin 127.0.0.1 "$PORT")" == "$PIN" ]] || fail "the served certificate changed across stop and start"
  member whoami >"$WORK/tw2.out" 2>&1 || { cat "$WORK/tw2.out"; fail "the member's lfrg whoami after start"; }
  record "team: stop and start kept the member token (lfrg whoami before and after) and the certificate ($PIN)"
  echo "ok  member token and certificate kept across stop and start"

  step "T4: lfrg hello shows only the member's repositories"
  record "team T4: SKIP (needs a host fixture with the member's account; .invalid host here)"

  step "T5: revoke drops a live UI session and lfrg"
  local csrf st
  csrf="$(curl -sk -c "$WORK/jar" "$URL/login" | sed -n 's/.*name="csrf" value="\([^"]*\)".*/\1/p' | sed -n 1p)"
  [[ -n "$csrf" ]] || fail "no CSRF field on /login"
  st="$(printf '%s' "$TOKEN" | curl -sk -o /dev/null -w '%{http_code}' -b "$WORK/jar" -c "$WORK/jar" \
    -H "Origin: $URL" -H 'Sec-Fetch-Site: same-origin' \
    --data-urlencode "csrf=$csrf" --data-urlencode "token@-" "$URL/login")"
  [[ "$st" == 303 ]] || fail "sign-in with the member token: $st"
  [[ "$(curl -sk -o /dev/null -w '%{http_code}' -b "$WORK/jar" "$URL/search?q=hello")" == 200 ]] || fail "the signed-in session does not answer"
  "${QS[@]}" principal revoke jane >/dev/null 2>"$WORK/revoke.err" || { cat "$WORK/revoke.err"; fail "principal revoke jane"; }
  st="$(curl -sk -o /dev/null -w '%{http_code}' -b "$WORK/jar" "$URL/search?q=hello")"
  [[ "$st" != 200 ]] || fail "the UI session still answers after revoke"
  record "team: after revoke the live UI session's next request is $st"
  rc=0
  member hello >"$WORK/hello2.out" 2>&1 || rc=$?
  [[ $rc == 2 ]] || { cat "$WORK/hello2.out"; fail "lfrg after revoke exits $rc, not 2"; }
  echo "ok  UI session dropped ($st); lfrg exits 2"

  step "T6: the member token is nowhere else"
  local where
  dcp logs --no-color >"$WORK/logs.txt" 2>&1
  "${QS[@]}" logs >>"$WORK/logs.txt" 2>&1 || true
  for c in $(dcp ps -aq); do docker inspect "$c"; done >"$WORK/inspect.json"
  for where in "$WORK/logs.txt" "$WORK/inspect.json"; do
    ! grep -qF "$TOKEN" "$where" || fail "the member token is in $(basename "$where")"
  done
  ! grep -rqF "$TOKEN" "$LF_STATE_DIR" || fail "the member token is in the quick start's state directory"
  ! grep -rqF "$TOKEN" "$XDG_CONFIG_HOME" 2>/dev/null || fail "the member token is in the operator's config directory"
  # The member's side: only lfrg's 0600 token file holds it (an agent
  # registered with `claude mcp add lanternfish -- lfrg mcp` keeps no token).
  local hits
  hits="$(grep -rlF "$TOKEN" "$JH" || true)"
  [[ "$(printf '%s\n' "$hits" | grep -c .)" == 1 ]] || fail "the member token is in more than one file under the member's HOME: $hits"
  [[ "$(stat -c '%a' "$hits" 2>/dev/null || stat -f '%Lp' "$hits")" == 600 ]] || fail "lfrg's token file is not 0600"
  ! grep -qF "$TOKEN" "$JH/.config/lanternfish/client.toml" || fail "the token is in client.toml"
  echo "ok  not in the logs, docker inspect, the state directory or client.toml"
}

if [[ $TEAM_SMOKE == 1 ]]; then
  team_smoke
  finished=1
  exit 0
fi

step "fixtures"
REPOS="$WORK/repos"
bash fixtures/make_fixtures.sh "$REPOS" >/dev/null
git clone -q "$REPOS/alpha.git" "$REPOS/wc"
git -C "$REPOS/wc" config user.email smoke@example.test
git -C "$REPOS/wc" config user.name smoke
# The working copy hides a branch and HEAD from fetches in its own config;
# the sidecar must serve them anyway (a hidden ref would never be indexed).
git -C "$REPOS/wc" checkout -q -b hidden
printf 'package wc\n\nfunc HiddenRefSmokeMarker() {}\n' >"$REPOS/wc/hidden_marker.go"
git -C "$REPOS/wc" add hidden_marker.go
git -C "$REPOS/wc" commit -qm "smoke: a commit on a branch the repository hides"
git -C "$REPOS/wc" checkout -q -
git -C "$REPOS/wc" config uploadpack.hideRefs refs/heads/hidden
git -C "$REPOS/wc" config --add transfer.hideRefs HEAD
git init -q "$REPOS/empty"
# An ordinary folder (R175): a symlink to a repository in it, a symlink
# out of it, a plain directory whose name the scan refuses, and a linked
# worktree of a repository it indexes. Nothing in it is unsearched, so
# every answer stays complete.
ln -s alpha.git "$REPOS/link"
ln -s "$WORK" "$REPOS/out"
mkdir -p "$REPOS/My Files/photos" && printf 'x\n' >"$REPOS/My Files/notes.txt"
git -C "$REPOS/wc" worktree add -q -b smoke-wt "$REPOS/wc-wt"
ls "$REPOS"

step "docker compose config -q (every file)"
Q="$ROOT/ops/quickstart"
LF_PORT=8765 LF_REPOS="$REPOS" LF_UID="$(id -u)" LF_GID="$(id -g)" \
  dc -f "$Q/compose.yaml" -f "$Q/compose.repos.yaml" config -q
LF_PORT=8765 dc -f "$Q/compose.yaml" config -q
LF_PORT=8765 dc -f "$Q/compose.yaml" -f "$Q/compose.v6.yaml" config -q
LF_ETC="$WORK" LF_SECRETS="$WORK" LF_BACKUP="$WORK" LF_LISTEN=127.0.0.1 \
  dc -f "$Q/compose.deploy.yaml" config -q
echo "ok  every file parses"

port_open() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }
PORT=""
for p in $(seq 18800 18899); do
  if ! port_open "$p"; then PORT="$p"; break; fi
done
[[ -n "$PORT" ]] || fail "no free port in 18800-18899"
URL="https://127.0.0.1:$PORT"

step "quickstart.sh up --repos (port $PORT)"
T0=$SECONDS
"${QS[@]}" up --repos "$REPOS" --port "$PORT" | tee "$WORK/up.out"
record "time from up to the first listening on the fixtures: $((SECONDS - T0)) s (includes scan, init, check-config)"
token_of() { sed -n 's/^            \([A-Za-z0-9_-]\{43\}\)$/\1/p' "$1" | sed -n 1p; }
TOKEN="$(token_of "$WORK/up.out")"
[[ -n "$TOKEN" ]] || fail "no token in up's output (attached stdout with log driver none: F18)"
record "token printed through run --rm with logging driver none: yes (F18)"
grep -q "^  open:     $URL/\$" "$WORK/up.out" || fail "up did not print $URL/"
grep -q '^skipped: out (symlink: ' "$WORK/up.out" || fail "the symlink out of the folder is not named"
! grep -qE '^skipped: (link|My Files|wc-wt)' "$WORK/up.out" || fail "a symlink inside, a plain directory or a linked worktree is listed"
grep -q 'skipped: 1; not searched: 0;' "$WORK/up.out" || fail "the ordinary folder counts something as not searched"
! grep -q 'may hide a repository' "$WORK/up.out" || fail "the banner says answers are incomplete for an ordinary folder"
grep -q 'configured: 6 repositories' "$WORK/up.out" || fail "configured count"
grep -q 'indexed: 5 of 6 configured repositories' "$WORK/up.out" || fail "up did not say 5 of 6 are indexed"
grep -q 'NOT INDEXED: 1 of 6' "$WORK/up.out" && grep -q 'local/empty  git://127.0.0.1:9418/empty/.git' "$WORK/up.out" ||
  fail "up did not name the repository with no commits as not indexed"
GEN1="$(sed -n 's/^ready: "generation":\([0-9]*\);.*/\1/p' "$WORK/up.out")"
[[ -n "$GEN1" ]] || fail "no generation in up's output"

step "the first 15 minutes: pasteable lines, MCP as an agent, lfrg with no environment"
# --help exits 0 with the usage on stdout.
"${QS[@]}" --help >"$WORK/help.out" 2>"$WORK/help.err" || fail "quickstart.sh --help did not exit 0"
grep -q 'quickstart.sh up --repos DIR' "$WORK/help.out" && [[ ! -s "$WORK/help.err" ]] || fail "--help: usage not on stdout"
# The banner: the https address, the pin, the lfrg mcp line; no token in
# an agent line, no http transport, no curl.
PIN="$(sed -n 's/^  certificate: \(sha256\/[0-9a-f]\{64\}\)$/\1/p' "$WORK/up.out")"
[[ -n "$PIN" ]] || fail "no certificate pin in the banner"
[[ "$("${QS[@]}" fingerprint)" == "$PIN" ]] || fail "fingerprint does not print the banner's pin"
[[ "$(served_pin 127.0.0.1 "$PORT")" == "$PIN" ]] || fail "the served certificate is not the banner's pin"
ADD="$(grep '^  claude mcp add ' "$WORK/up.out" || true)"
[[ "$ADD" == "  claude mcp add lanternfish -- $LFRG mcp" ]] || fail "up did not print the lfrg mcp line: $ADD"
grep -qxF "            check:  $LFRG whoami" "$WORK/up.out" || fail "up did not print the lfrg whoami check"
! grep -qE -- '--transport http|Bearer|curl |http://' "$WORK/up.out" || fail "up printed an http, Bearer or curl line"
# Plain http to the TLS port gets no HTTP answer.
PLAIN="$(curl -s -o /dev/null -w '%{http_code}' --max-time 10 "http://127.0.0.1:$PORT/login" || true)"
[[ "$PLAIN" == 000 ]] || fail "plain http to the port got HTTP $PLAIN"
# MCP over https, as a client with the token does it.
mcp() { # TOKEN JSON -> the response body
  printf 'header = "Authorization: Bearer %s"\n' "$1" |
    curl -ksS --config - --max-time 30 -X POST "$URL/mcp" -H 'Content-Type: application/json' \
      -H 'Accept: application/json, text/event-stream' -d "$2"
}
mcp "$TOKEN" '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}' |
  grep '"serverInfo"' >/dev/null || fail "MCP initialize"
CALL="$(mcp "$TOKEN" '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"search_code","arguments":{"query":"HttpClient","k":50}}}')"
python3 -I -c '
import json, sys
t = sys.stdin.read()
v = json.loads(t[t.index("{"):])
c = v["result"]["structuredContent"]
# An ordinary folder: complete (R175).
assert c.get("complete") is True, c.get("complete")
' <<<"$CALL" || fail "MCP tools/call search_code: ${CALL:0:300}"
# A wrong token is 401 and a foreign Host is 403 on /mcp.
[[ "$(printf 'header = "Authorization: Bearer not-a-token-0123456789"\n' | curl -ks --config - -o /dev/null -w '%{http_code}' -X POST "$URL/mcp" -H 'Content-Type: application/json' -d '{}')" == 401 ]] ||
  fail "/mcp: a wrong token is not 401"
[[ "$(printf 'header = "Authorization: Bearer %s"\n' "$TOKEN" | curl -ks --config - -o /dev/null -w '%{http_code}' -X POST "$URL/mcp" -H 'Host: evil.test' -H 'Content-Type: application/json' -d '{}')" == 403 ]] ||
  fail "/mcp: Host evil.test is not 403"
# The files `up` wrote: a 0600 token file bound to the server and pin, and
# a client.toml that pins the certificate.
CFG="$XDG_CONFIG_HOME/lanternfish"
[[ "$(cat "$CFG/quickstart-$P.token")" == "$TOKEN
# lfrg setup: server=$URL pin=$PIN" ]] || fail "the token file does not hold the token and its binding"
[[ "$(stat -c '%a' "$CFG/quickstart-$P.token" 2>/dev/null || stat -f '%Lp' "$CFG/quickstart-$P.token")" == 600 ]] || fail "the token file is not 0600"
grep -qxF "server = \"$URL\"" "$CFG/client.toml" && grep -qxF "token_file = \"$CFG/quickstart-$P.token\"" "$CFG/client.toml" &&
  grep -qxF "pin = \"$PIN\"" "$CFG/client.toml" || fail "client.toml: $(cat "$CFG/client.toml")"
! grep -qF "$TOKEN" "$CFG/client.toml" || fail "the token is in client.toml"
# lfrg with no LANTERNFISH_* variable and no flag: the config `up` wrote
# (under XDG_CONFIG_HOME) is all there is. HOME is a throwaway.
mkdir -m 0700 "$WORK/home"
lfrg_clean() { env -u LANTERNFISH_TOKEN -u LANTERNFISH_TOKEN_FILE -u LANTERNFISH_SERVER HOME="$WORK/home" "$LFRG" "$@"; }
lfrg_clean whoami >"$WORK/whoami.out" 2>&1 || { cat "$WORK/whoami.out"; fail "lfrg whoami with the written files failed"; }
OUT="$(lfrg_clean HttpClient)" || fail "lfrg with no environment failed (exit $?)"
grep -q '^local/alpha' <<<"$OUT" || fail "lfrg with no environment found nothing: ${OUT:0:200}"
# MCP through lfrg mcp, as Claude Code runs it.
MCPIN='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
MCPOUT="$(printf '%s\n' "$MCPIN" | lfrg_clean mcp 2>"$WORK/mcp.err")" || { cat "$WORK/mcp.err"; fail "lfrg mcp failed"; }
grep -q '"serverInfo"' <<<"$MCPOUT" && grep -q 'search_code' <<<"$MCPOUT" || fail "lfrg mcp: ${MCPOUT:0:300}"
! grep -qF "$TOKEN" <<<"$MCPOUT" || fail "lfrg mcp printed the token"
record "lfrg: whoami, a search and lfrg mcp (initialize, tools/list) worked from the pinned files with no environment variables"
echo "ok  https, pin, the lfrg mcp line, no http answer, MCP over https and through lfrg, pinned files"
# The evaluator's whole journey, from the start of this run (an image build
# included when the smoke built it) to a working agent and lfrg.
((SECONDS - T_JOURNEY < 900)) || fail "the journey to a working agent took $((SECONDS - T_JOURNEY)) s, over the 15 minute bar"
record "journey to a working agent and lfrg: $((SECONDS - T_JOURNEY)) s (bar: 900 s)"

# ---- HTTP helpers: a token reaches curl on stdin, never in argv.
search() { # TOKEN QUERY -> sorted distinct repos, or ERROR <json>
  printf 'header = "Authorization: Bearer %s"\n' "$1" |
    curl -ksS --config - --max-time 30 -X POST "$URL/v1/tools/search_code" \
      -H 'Content-Type: application/json' \
      -d "{\"query\": \"$2\", \"k\": null, \"mode\": \"files\", \"refs\": [\"refs/**\"]}" |
    python3 -I -c '
import json, sys
v = json.load(sys.stdin)
if "results" not in v:
    print("ERROR " + json.dumps(v)[:300]); sys.exit(0)
print(" ".join(sorted({r["repo"] for r in v["results"] if isinstance(r.get("repo"), str)})))'
}
code() { # TOKEN -> HTTP status of a search
  printf 'header = "Authorization: Bearer %s"\n' "$1" |
    curl -ks --config - -o /dev/null -w '%{http_code}' --max-time 30 -X POST "$URL/v1/tools/search_code" \
      -H 'Content-Type: application/json' -d '{"query": "HttpClient"}'
}
WANT_HTTP="local/alpha local/alpha-fork local/vendorer local/wc"
every_repo_answers() { # TOKEN
  local a="" e="" i
  for i in $(seq 1 90); do
    a="$(search "$1" HttpClient 2>/dev/null || true)"
    e="$(search "$1" CRLF_MARKER 2>/dev/null || true)"
    [[ "$a" == "$WANT_HTTP" && "$e" == "local/edge" ]] && return 0
    sleep 2
  done
  fail "search: HttpClient -> '$a', CRLF_MARKER -> '$e'"
}
csrf_of() { sed -n 's/.*name="csrf" value="\([^"]*\)".*/\1/p' | sed -n 1p; }
sign_in() { # TOKEN JAR -> 0 when signed in
  local csrf st
  csrf="$(curl -ks -c "$2" "$URL/login" | csrf_of)"
  [[ -n "$csrf" ]] || fail "no CSRF field on /login"
  st="$(printf '%s' "$1" | curl -ks -o /dev/null -w '%{http_code}' -b "$2" -c "$2" \
    -H "Origin: $URL" -H 'Sec-Fetch-Site: same-origin' \
    --data-urlencode "csrf=$csrf" --data-urlencode "token@-" "$URL/login")"
  [[ "$st" == 303 ]]
}

step "sign in, search, open a file"
every_repo_answers "$TOKEN"
echo "ok  every repository with commits answers; nothing else is returned"
GOT="$(search "$TOKEN" HiddenRefSmokeMarker 2>/dev/null || true)"
[[ "$GOT" == "local/wc" ]] || fail "a branch the repository hides from fetches was not indexed: '$GOT'"
echo "ok  a branch and HEAD the repository hides are served and indexed"
sign_in "$TOKEN" "$WORK/jar" || fail "sign-in with the printed token"
PAGE="$(curl -ks -b "$WORK/jar" "$URL/search?q=HttpClient&refs=refs%2F**")"
grep -q 'local/alpha' <<<"$PAGE" && grep -q 'http_client.go' <<<"$PAGE" || fail "search page has no results"
grep -q '<strong>Complete</strong>' <<<"$PAGE" || fail "the search page of an ordinary folder is not complete"
PAGE="$(curl -ks -b "$WORK/jar" "$URL/file?repo=local%2Fwc&path=src%2Fhttp_client.go")"
grep -q '<tr id="L1">' <<<"$PAGE" || fail "the file view has no lines"
[[ "$(code not-a-token-0123456789)" == 401 ]] || fail "a wrong token is not 401"
REDIRECT="$(curl -ks -o /dev/null -w '%{http_code} %{redirect_url}' -H "Host: localhost:$PORT" "$URL/login?x=1")"
[[ "$REDIRECT" == "302 $URL/login?x=1" ]] ||
  fail "a page GET on localhost is not redirected to $URL/login?x=1: $REDIRECT"
[[ "$(curl -ks -o /dev/null -w '%{http_code}' -X POST -H "Host: localhost:$PORT" "$URL/login")" == 400 ]] ||
  fail "a POST with a Host other than public_url's is not 400"
LOCALHOST="$(curl -ks -X POST -H "Host: localhost:$PORT" "$URL/login")"
grep -qF "Open $URL instead." <<<"$LOCALHOST" || fail "the 400 for localhost does not say 'Open $URL instead.': ${LOCALHOST:0:300}"
APISEARCH() { # TOKEN -> HTTP status of /api/search
  printf 'header = "Authorization: Bearer %s"\n' "$1" |
    curl -ks --config - -o "$WORK/api.out" -w '%{http_code}' --max-time 30 -X POST "$URL/api/search" \
      -H 'Content-Type: application/json' -d '{"Q":"HttpClient","Opts":{"MaxDocDisplayCount":5}}'
}
[[ "$(APISEARCH "$TOKEN")" == 200 ]] || fail "/api/search on an ordinary folder: $(head -c 300 "$WORK/api.out")"
echo "ok  sign-in, search page, file view; wrong token 401; Host localhost: GET 302 to $URL/login, POST 400 naming $URL"
EMPTY="$(search "$TOKEN" HttpClient)"
[[ " $EMPTY " != *" local/empty "* ]] || fail "unexpected: the empty repository answers"
record "repository with no commits: not in results; up names it NOT INDEXED (from the daemon's startup_unserved log line); the search page does not (B1)"

# ---- lfrg open (macOS): curl plays the browser on the per-run name.
OPEN_PID=""
open_get() { # NAME TARGET [CURL ARGS...]: headers in $WORK/open-NAME.h, body in $WORK/open-NAME.b
  local n="$1" t="$2"
  shift 2
  curl -sS --max-time 60 --resolve "$OPEN_HOST:$OPEN_PORT:127.0.0.1" -D "$WORK/open-$n.h" -o "$WORK/open-$n.b" \
    -w '%{http_code}' "$@" "http://$OPEN_HOST:$OPEN_PORT$t"
}
no_token_received() { # TOKEN...: in nothing lfrg open sent curl, nor on its terminal
  local t
  for t in "$@"; do
    ! grep -qF "$t" "$WORK"/open-*.h "$WORK"/open-*.b "$WORK/open.err" || fail "lfrg open showed a sign-in token"
  done
}
if [[ "$(uname -s)" == Darwin ]]; then
  step "lfrg open: the web page through lfrg, signed in"
  grep -qxF "  browser:  $LFRG open" "$WORK/up.out" || fail "the banner does not name $LFRG open: $(grep -A2 '^  browser:' "$WORK/up.out")"
  # Not through lfrg_clean: a function in the background is a shell of its
  # own, and OPEN_PID must be lfrg itself for the signals below.
  (exec env -u LANTERNFISH_TOKEN -u LANTERNFISH_TOKEN_FILE -u LANTERNFISH_SERVER HOME="$WORK/home" \
    "$LFRG" open --no-browser) 2>"$WORK/open.err" &
  OPEN_PID=$!
  LINK=""
  for _ in $(seq 1 60); do
    LINK="$(sed -n 's#^  \(http://lf-[a-z2-7]*\.localhost:[0-9]*/\.lfrg/start?code=[A-Za-z0-9_-]*\)$#\1#p' "$WORK/open.err" | sed -n 1p)"
    [[ -z "$LINK" ]] || break
    kill -0 "$OPEN_PID" 2>/dev/null || fail "lfrg open ended: $(cat "$WORK/open.err")"
    sleep 1
  done
  [[ -n "$LINK" ]] || fail "lfrg open printed no start link: $(cat "$WORK/open.err")"
  OPEN_HOST="${LINK#http://}"
  OPEN_HOST="${OPEN_HOST%%/*}"
  OPEN_PORT="${OPEN_HOST##*:}"
  OPEN_HOST="${OPEN_HOST%:*}"
  [[ "$(open_get start "${LINK#http://"$OPEN_HOST:$OPEN_PORT"}" -H 'Sec-Fetch-Site: none')" == 303 ]] ||
    fail "the start link: $(head -1 "$WORK/open-start.h")"
  OPEN_COOKIE="$(tr -d '\r' <"$WORK/open-start.h" | sed -n 's/^[Ss]et-[Cc]ookie: \(lfrg_open=[^;]*\);.*/\1/p')"
  [[ -n "$OPEN_COOKIE" ]] || fail "the start link set no cookie"
  [[ "$(open_get page '/search?q=HttpClient&refs=refs%2F**' -H "Cookie: $OPEN_COOKIE")" == 200 ]] ||
    fail "the search page through lfrg open: $(head -1 "$WORK/open-page.h")"
  grep -q 'local/alpha' "$WORK/open-page.b" && grep -q 'http_client.go' "$WORK/open-page.b" ||
    fail "the search page through lfrg open has no results"
  [[ "$(open_get again "${LINK#http://"$OPEN_HOST:$OPEN_PORT"}" -H 'Sec-Fetch-Site: none')" == 403 ]] ||
    fail "the start link worked twice"
  no_token_received "$TOKEN"
  record "lfrg open: start link 303 with the cookie, the signed-in search page, the link refused a second time; no token received"
  echo "ok  lfrg open: start link, signed-in search page, no token in what curl received"
fi

step "exposure"
NETC="$(dcp ps -q net)"
BINDS="$(docker inspect -f '{{json .NetworkSettings.Ports}}' "$NETC")"
# [::1]: published beside 127.0.0.1 where the host has ::1, unless the
# engine refused it (the fallback note); recorded either way.
if grep -q 'cannot publish on \[::1\]' "$WORK/up.out"; then V6CASE=fallback
elif host_has_v6; then V6CASE=held
else V6CASE=none; fi
WANT_HOSTS='["127.0.0.1"]'
[[ $V6CASE != held ]] || WANT_HOSTS='["127.0.0.1", "::1"]'
python3 -I -c '
import json, sys
ports = json.loads(sys.argv[1])
hosts = sorted({b["HostIp"] for v in ports.values() if v for b in v})
assert hosts == json.loads(sys.argv[2]), (hosts, ports)
' "$BINDS" "$WANT_HOSTS" || fail "published on other than $WANT_HOSTS: $BINDS"
case $V6CASE in
  held)
    [[ "$(served_pin ::1 "$PORT")" == "$PIN" ]] || fail "[::1]:$PORT does not serve the quick start's certificate"
    record "[::1]: published and held by the quick start while it runs ([::1]:$PORT serves its certificate)" ;;
  fallback) record "[::1]: this engine refused the publish; the fallback note was printed; 127.0.0.1 only" ;;
  none) record "[::1]: this host has no ::1; 127.0.0.1 only" ;;
esac
for c in $(dcp ps -q); do
  [[ "$c" == "$NETC" ]] && continue
  case "$(docker inspect -f '{{json .HostConfig.PortBindings}}' "$c")" in
    '{}'|null) ;;
    *) fail "a container other than net publishes a port" ;;
  esac
done
# No anonymous volume (design notes, not published): every volume mounted into a
# project container is conf or data; the VOLUME path is otherwise a tmpfs.
for c in $(dcp ps -aq); do
  for v in $(docker inspect -f '{{range .Mounts}}{{if eq .Type "volume"}}{{.Name}} {{end}}{{end}}' "$c"); do
    [[ "$v" == "${P}_conf" || "$v" == "${P}_data" ]] || fail "container $c mounts volume $v (anonymous?)"
  done
done
echo "ok  only 127.0.0.1 (and [::1]: $V6CASE) published, only by net; no volume but conf and data mounted"
PROBE="$(docker run --rm "${RUNL[@]}" --network "${P}_default" --tmpfs /var/lib/lanternfish --tmpfs /tmp --read-only \
  --cap-drop ALL --security-opt no-new-privileges --entrypoint /bin/bash "$IMAGE" -c '
  for p in 9418 18766 18765; do
    if (exec 3<>/dev/tcp/net/$p) 2>/dev/null; then echo "open $p"; else echo "closed $p"; fi
  done
  if git ls-remote git://net:9418/alpha.git >/dev/null 2>&1; then echo "git open"; else echo "git closed"; fi')"
echo "$PROBE"
[[ "$PROBE" == "closed 9418
closed 18766
open 18765
git closed" ]] || fail "from another container on the project network: $PROBE"
record "gateway mode: $(docker network inspect -f '{{index .Options "com.docker.network.bridge.gateway_mode_ipv4"}}' "${P}_default")"
OWN="$(dcp exec -T git stat -c '%u:%g %a' /repos /repos/alpha.git/HEAD | tr '\n' ' ')"
record "git sidecar (uid $(id -u):$(id -g) on the host) sees /repos and alpha.git/HEAD as: $OWN"

step "secrets"
MODES="$(docker run --rm "${RUNL[@]}" --network none --user 10001:10001 --read-only --tmpfs /var/lib/lanternfish \
  -v "${P}_conf:/c:ro" -v "${P}_data:/d:ro" --entrypoint /bin/bash "$IMAGE" -c \
  'stat -c "%n %u %a" /c /c/secrets /c/lanternfish.toml /c/secrets/* /d')"
echo "$MODES"
WANT_MODES="/c 10001 700
/c/secrets 10001 700
/c/lanternfish.toml 10001 600
/c/secrets/ops.token 10001 600
/c/secrets/signin.token 10001 600
/c/secrets/tls.crt 10001 600
/c/secrets/tls.key 10001 600
/c/secrets/tls.name 10001 600
/c/secrets/tokens.json 10001 600
/d 10001 700"
[[ "$MODES" == "$WANT_MODES" ]] || fail "conf or data owner/mode"
OPS="$(docker run --rm "${RUNL[@]}" --network none --user 10001:10001 --read-only --tmpfs /var/lib/lanternfish \
  -v "${P}_conf:/c:ro" --entrypoint /bin/cat "$IMAGE" /c/secrets/ops.token)"
[[ ${#OPS} -eq 43 ]] || fail "ops token shape"
no_tokens() { # WHAT FILE
  ! grep -qF -e "$TOKEN" -e "$OPS" "$2" || fail "$1 contains a token"
}
for c in $(dcp ps -aq); do docker inspect "$c"; done >"$WORK/inspect.json"
no_tokens "docker inspect" "$WORK/inspect.json"
dcp logs --no-color >"$WORK/logs.txt" 2>&1
"${QS[@]}" logs >>"$WORK/logs.txt" 2>&1
no_tokens "the compose logs" "$WORK/logs.txt"
echo "ok  conf 10001/0700, files 0600; no token in docker inspect or the logs"

step "stop; another program with another certificate on the port"
"${QS[@]}" stop
# A TLS listener with its own certificate on 127.0.0.1:$PORT: lfrg must
# refuse it in the handshake and send it nothing.
OTHER="$WORK/other"
mkdir -m 0700 "$OTHER"
openssl req -x509 -newkey rsa:2048 -nodes -keyout "$OTHER/key.pem" -out "$OTHER/cert.pem" -days 2 \
  -subj /CN=127.0.0.1 >/dev/null 2>&1 || fail "openssl could not make the other certificate"
python3 -I -c '
import socket, ssl, sys
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(sys.argv[2] + "/cert.pem", sys.argv[2] + "/key.pem")
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", int(sys.argv[1]))); s.listen(8)
log = open(sys.argv[2] + "/seen", "ab", buffering=0)
print("ready", flush=True)
while True:
    c, _ = s.accept(); c.settimeout(10)
    try:
        t = ctx.wrap_socket(c, server_side=True)
        d = t.recv(65536)
        log.write(b"DATA " + d + b"\n")
    except Exception as e:
        log.write(b"NONE " + type(e).__name__.encode() + b"\n")
    finally:
        c.close()' "$PORT" "$OTHER" >"$OTHER/out" 2>&1 &
OTHER_PID=$!
for _ in $(seq 1 50); do grep -q ready "$OTHER/out" 2>/dev/null && break; sleep 0.1; done
grep -q ready "$OTHER/out" || fail "the other listener did not start: $(cat "$OTHER/out")"
if lfrg_clean whoami >"$WORK/other-whoami.out" 2>&1; then fail "lfrg whoami accepted another certificate"; fi
grep -q 'is not the one lfrg was set up for' "$WORK/other-whoami.out" || fail "lfrg whoami: $(cat "$WORK/other-whoami.out")"
OTHERMCP="$(printf '%s\n' "$MCPIN" | lfrg_clean mcp 2>&1 || true)"
grep -q 'is not the one lfrg was set up for' <<<"$OTHERMCP" || fail "lfrg mcp: ${OTHERMCP:0:300}"
! grep -qF "$TOKEN" "$WORK/other-whoami.out" && ! grep -qF "$TOKEN" <<<"$OTHERMCP" || fail "lfrg printed the token"
[[ -s "$OTHER/seen" ]] || fail "lfrg never reached the other listener"
! grep -q '^DATA' "$OTHER/seen" || fail "the other listener read a request: $(head -c 300 "$OTHER/seen")"
record "after stop, a TLS listener with another certificate on 127.0.0.1:$PORT: lfrg whoami and lfrg mcp refused it in the handshake; it read no request ($(sort -u "$OTHER/seen" | tr '\n' ' '))"
# start while it holds the port: the held-port text, nothing started.
if "${QS[@]}" start >"$WORK/held.out" 2>&1; then cat "$WORK/held.out"; fail "start went on while another program held the port"; fi
grep -qF "port $PORT on 127.0.0.1 is held by another program, so the quick start cannot start." "$WORK/held.out" ||
  fail "start: not the held-port text: $(cat "$WORK/held.out")"
[[ -z "$(docker ps -q --filter "label=com.docker.compose.project=$P" --filter status=running)" ]] ||
  fail "start while the port was held left containers running"
kill "$OTHER_PID" 2>/dev/null; wait "$OTHER_PID" 2>/dev/null || true
echo "ok  lfrg refused another certificate and sent nothing; start named the held port"

step "start: a new sign-in token"
"${QS[@]}" start | tee "$WORK/start.out"
GEN2="$(sed -n 's/^ready: "generation":\([0-9]*\);.*/\1/p' "$WORK/start.out")"
[[ -n "$GEN2" && "$GEN2" -ge "$GEN1" ]] || fail "generation after start: '$GEN2' < $GEN1"
NEW="$("${QS[@]}" token)"
[[ -n "$NEW" && "$NEW" != "$TOKEN" ]] || fail "the token did not change at start"
[[ "$(code "$TOKEN")" == 401 ]] || fail "the token from before the start still works"
[[ "$(head -1 "$CFG/quickstart-$P.token")" == "$NEW" ]] || fail "start did not write the new token to lfrg's file"
lfrg_clean whoami >/dev/null 2>&1 || fail "lfrg whoami after start"
grep -qF "open $URL/ (certificate $PIN)" "$WORK/start.out" || fail "start did not name $URL and the pin"
OLD_TOKEN="$TOKEN"
TOKEN="$NEW"
sign_in "$TOKEN" "$WORK/jar2" || fail "sign-in after start"
every_repo_answers "$TOKEN"
"${QS[@]}" start >"$WORK/start2.out" 2>&1 || fail "start on a running quick start failed"
grep -qF "the quick start is running ($URL/); nothing changed" "$WORK/start2.out" || fail "start on a running quick start: $(cat "$WORK/start2.out")"
[[ "$("${QS[@]}" token)" == "$TOKEN" ]] || fail "start on a running quick start changed the token"
echo "ok  new token, the old one 401, lfrg follows; generation $GEN2 >= $GEN1; start while running changes nothing"
if [[ -n "$OPEN_PID" ]]; then
  step "lfrg open after the restart: the next page signs in with the new token"
  [[ "$(open_get page2 '/search?q=HttpClient&refs=refs%2F**' -H "Cookie: $OPEN_COOKIE")" == 200 ]] ||
    fail "the search page through lfrg open after start: $(head -1 "$WORK/open-page2.h") $(cat "$WORK/open.err")"
  grep -q 'local/alpha' "$WORK/open-page2.b" || fail "the search page through lfrg open after start has no results"
  kill -INT "$OPEN_PID"
  OPEN_RC=0
  wait "$OPEN_PID" || OPEN_RC=$?
  OPEN_PID=""
  [[ "$OPEN_RC" == 0 ]] || fail "lfrg open exited $OPEN_RC on Ctrl-C: $(cat "$WORK/open.err")"
  grep -qF "lfrg open: ended (signed out of the server)." "$WORK/open.err" || fail "lfrg open did not say it ended: $(cat "$WORK/open.err")"
  [[ "$(open_get gone / -H "Cookie: $OPEN_COOKIE" 2>/dev/null)" != 200 ]] || fail "lfrg open still answers after its end"
  no_token_received "$TOKEN" "$OLD_TOKEN"
  record "lfrg open: after stop and start the next page was served with the new token; Ctrl-C ended it, signed out; no token received"
  echo "ok  lfrg open follows the new token; Ctrl-C ends it, signed out"
fi

step "rotate-token"
GITC="$(dcp ps -q git)"
GIT_STARTED="$(docker inspect -f '{{.State.StartedAt}}' "$GITC")"
"${QS[@]}" rotate-token | tee "$WORK/rotate.out"
NEW="$(token_of "$WORK/rotate.out")"
[[ -n "$NEW" && "$NEW" != "$TOKEN" ]] || fail "rotate-token printed no new token"
[[ "$(code "$TOKEN")" == 401 ]] || fail "the old token still works"
[[ "$(head -1 "$XDG_CONFIG_HOME/lanternfish/quickstart-$P.token")" == "$NEW" ]] || fail "rotate-token did not update the token file"
sign_in "$NEW" "$WORK/jar3" || fail "sign-in with the new token"
[[ "$(docker inspect -f '{{.State.StartedAt}}' "$GITC")" == "$GIT_STARTED" ]] || fail "the git sidecar was restarted"
printf 'package wc\n\nfunc RotateSmokeMarker() {}\n' >"$REPOS/wc/rotate_marker.go"
git -C "$REPOS/wc" add rotate_marker.go
git -C "$REPOS/wc" commit -qm "smoke: a commit after the daemon's restart"
GOT="" T1=$SECONDS
# A quiet repository is polled at most every [sync] max_interval_s (300 s
# in the quick start, +10% jitter), then indexed: wait past that ceiling.
while ((SECONDS - T1 < 420)); do
  GOT="$(search "$NEW" RotateSmokeMarker 2>/dev/null || true)"
  [[ "$GOT" == "local/wc" ]] && break
  sleep 3
done
[[ "$GOT" == "local/wc" ]] || fail "a commit made after rotate-token was not fetched in 420 s: '$GOT'"
record "a new commit in a quiet repository became searchable after $((SECONDS - T1)) s (poll ceiling 300 s)"
echo "ok  old token 401; new token signs in; the sidecar (not restarted) serves a new commit to the restarted daemon"
TOKEN="$NEW"

step "down and up, with directories that may hide a repository"
# Clones git cannot fetch whole, a name the scan refuses and a .git file
# that points out of the folder: each is named with its remedy, and every
# answer says it is incomplete (setup_skipped, count 4).
mkdir "$REPOS/gitfile" && printf 'gitdir: /elsewhere\n' >"$REPOS/gitfile/.git"
git clone -q --depth 1 "file://$REPOS/alpha.git" "$REPOS/shallow"
git clone -q --bare "$REPOS/alpha.git" "$WORK/filtersrc.git"
git -C "$WORK/filtersrc.git" config uploadpack.allowFilter true
git clone -q --filter=blob:none -o upstream "file://$WORK/filtersrc.git" "$REPOS/partial"
git clone -q "$REPOS/alpha.git" "$REPOS/has space"
# Inside a working copy (R175 round 3): a recursive clone's submodule is
# indexed from the superproject's .git/modules, and a clone nested in the
# working copy from its own .git. Both are searched; neither is skipped.
git init -q "$WORK/libsrc"
printf 'package lib\n\nfunc SubmoduleSmokeMarker() {}\n' >"$WORK/libsrc/lib.go"
git -C "$WORK/libsrc" add lib.go
git -C "$WORK/libsrc" -c user.email=smoke@example.test -c user.name=smoke commit -qm "smoke: a submodule's own commit"
git clone -q "$REPOS/alpha.git" "$WORK/supersrc"
git -C "$WORK/supersrc" -c protocol.file.allow=always submodule add -q "file://$WORK/libsrc" lib
git -C "$WORK/supersrc" -c user.email=smoke@example.test -c user.name=smoke commit -qm "smoke: a submodule"
git -c protocol.file.allow=always clone -q --recurse-submodules "file://$WORK/supersrc" "$REPOS/super"
git clone -q "file://$WORK/libsrc" "$REPOS/super/nested"
printf 'package spaced\n\nfunc SpacedNameSmokeMarker() {}\n' >"$REPOS/has space/spaced_marker.go"
git -C "$REPOS/has space" add spaced_marker.go
git -C "$REPOS/has space" -c user.email=smoke@example.test -c user.name=smoke commit -qm "smoke: only the skipped repository holds this"
"${QS[@]}" down
# `down` keeps named volumes, and would keep anonymous ones (A2): none of
# the volumes our containers mounted is left, apart from conf and data.
LEFT="$(anon_left)"
[[ -z "$LEFT" ]] || fail "down left an anonymous volume: $(echo $LEFT)"
"${QS[@]}" up --repos "$REPOS" --port "$PORT" | tee "$WORK/up2.out"
UP2="$(token_of "$WORK/up2.out")"
[[ -n "$UP2" && "$UP2" != "$TOKEN" ]] || fail "up did not make a new token"
grep -q 'sign-in token: new' "$WORK/up2.out" || fail "init did not say the token is new"
[[ "$(code "$TOKEN")" == 401 ]] || fail "the token from before up still works"
TOKEN="$UP2"
GEN3="$(sed -n 's/^ready: "generation":\([0-9]*\);.*/\1/p' "$WORK/up2.out")"
[[ -n "$GEN3" && "$GEN3" -ge "$GEN2" ]] || fail "generation after down/up: '$GEN3' < $GEN2 (data lost?)"
[[ "$(search "$TOKEN" RotateSmokeMarker)" == "local/wc" ]] || fail "data did not survive down and up"
echo "ok  a new token; generation $GEN3; data kept"
grep -q '^skipped: gitfile (git_file: ' "$WORK/up2.out" || fail "the .git file is not named with its remedy"
# The remedies name the folder's host path (as quickstart.sh resolves it),
# so they work from any directory.
RREPOS="$(cd "$REPOS" && pwd -P)"
grep -qF "skipped: shallow (shallow_clone: run \`git -C '$RREPOS/shallow' fetch --unshallow\`, then up again)" "$WORK/up2.out" || fail "the shallow clone is not named with its remedy"
grep -qF "\`git -C '$RREPOS/partial' fetch --refetch upstream\`" "$WORK/up2.out" || fail "the partial clone's remedy does not name its remote"
grep -q '^note: repositories nested inside a working copy more than 3' "$WORK/up2.out" || fail "up does not say how deep it looks inside a working copy"
! grep -qE '^skipped: super' "$WORK/up2.out" || fail "the recursive clone or the nested clone is listed"
GOT="$(search "$TOKEN" SubmoduleSmokeMarker 2>/dev/null || true)"
[[ "$GOT" == "local/super/lib local/super/nested" ]] || fail "the submodule and the nested clone are not both searched: '$GOT'"
echo "ok  a recursive clone's submodule and a clone nested in a working copy are indexed"
grep -q '^skipped: has space (name: ' "$WORK/up2.out" || fail "the name with a space is not named"
grep -q 'skipped: 5; not searched: 4;' "$WORK/up2.out" || fail "up2: the counts"
grep -q '4 of them may hide a repository' "$WORK/up2.out" || fail "the banner does not say answers are incomplete"
CALL="$(mcp "$TOKEN" '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"search_code","arguments":{"query":"HttpClient","k":50}}}')"
python3 -I -c '
import json, sys
t = sys.stdin.read()
v = json.loads(t[t.index("{"):])
c = v["result"]["structuredContent"]
assert c.get("complete") is False, c.get("complete")
s = [x for x in c["skipped"] if x["reason"] == "setup_skipped"]
assert len(s) == 1 and s[0]["count"] == 4 and "repo" not in s[0].get("scope", {}), c["skipped"]
assert c["results"], "nothing found"
' <<<"$CALL" || fail "MCP search_code with skipped directories: ${CALL:0:300}"
# Something only the skipped repository holds: no result, and not complete.
CALL="$(mcp "$TOKEN" '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search_code","arguments":{"query":"SpacedNameSmokeMarker","k":50}}}')"
python3 -I -c '
import json, sys
t = sys.stdin.read()
v = json.loads(t[t.index("{"):])
c = v["result"]["structuredContent"]
assert c.get("complete") is False and not c["results"], c
assert any(x["reason"] == "setup_skipped" for x in c["skipped"]), c["skipped"]
' <<<"$CALL" || fail "a search for what only the skipped repository holds: ${CALL:0:300}"
rc=0
OUT="$(lfrg_clean HttpClient 2>&1)" || rc=$?
[[ $rc == 3 ]] || fail "lfrg with skipped directories: exit $rc, not 3 (incomplete): ${OUT:0:300}"
grep -q 'setup_skipped' <<<"$OUT" || fail "lfrg did not name setup_skipped: ${OUT:0:300}"
[[ "$(APISEARCH "$TOKEN")" == 422 ]] || fail "/api/search with skipped directories is not 422: $(head -c 300 "$WORK/api.out")"
sign_in "$TOKEN" "$WORK/jar2" || fail "sign-in after down and up"
PAGE="$(curl -ks -b "$WORK/jar2" "$URL/search?q=HttpClient&refs=refs%2F**")"
grep -q 'Incomplete: directories skipped at setup' <<<"$PAGE" || fail "the search page does not say the setup skipped directories"
record "skipped directories: every answer is complete: false with one setup_skipped entry (count 4); lfrg exit 3; /api/search 422"
echo "ok  directories that may hide a repository: named with remedies; every answer incomplete"
# The later steps count the folder's repositories as before.
rm -rf "$REPOS/super"

step "fetch failures, first start and restarts"
# 127.0.0.1:9 inside the daemon's network namespace: refused at once, and
# nothing leaves the machine.
BAD="https://127.0.0.1:9/none.git"
ok_up() { # OUT ARGS...: up must exit 0
  local out="$1"; shift
  "${QS[@]}" up "$@" --port "$PORT" >"$out" 2>&1 || { cat "$out"; fail "up $* did not go on"; }
  cat "$out"
}
refused_up() { # OUT ARGS...: up must refuse an index that serves nothing
  local out="$1"; shift
  if "${QS[@]}" up "$@" --port "$PORT" >"$out" 2>&1; then cat "$out"; fail "up $* exited 0 over nothing served"; fi
  cat "$out"
  grep -q 'no configured repository could be fetched' "$out" || fail "up $*: the cause is not printed"
  grep -qF "$BAD" "$out" || fail "up $*: the failed URL is not named"
  grep -A1 -F "$BAD" "$out" | grep 'fetch failed:' >/dev/null || fail "up $*: the reason is not the failed fetch"
  ! grep -q 'LF_WAIT_S' "$out" || fail "up $*: the size of the repositories was blamed"
  ! grep -q '^ready: ' "$out" || fail "up $*: said ready"
  [[ -z "$(token_of "$out")" ]] || fail "up $*: a token was printed over nothing served"
  [[ -z "$(docker ps -q --filter "label=com.docker.compose.project=$P" --filter status=running)" ]] ||
    fail "up $*: containers still running"
}
# GOOD, then TYPO without a destroy: the old index answers at once; up must
# wait for this start's own answer and refuse.
"${QS[@]}" destroy --yes >/dev/null
ok_up "$WORK/fa1.out" --repos "$REPOS"
T2=$SECONDS
refused_up "$WORK/fa2.out" --url "$BAD"
record "restart over an index with only an unreachable URL: up refused after $((SECONDS - T2)) s, containers stopped"
# Again at once, inside the failed fetch's backoff: the start retries it,
# and the reason is the failed fetch, never "nothing to index".
refused_up "$WORK/fa2b.out" --url "$BAD"
# GOOD again, then GOOD plus TYPO without a destroy: goes on, names both
# missing repositories, and the good ones answer.
ok_up "$WORK/fa3.out" --repos "$REPOS"
grep -q 'indexed: 5 of 6' "$WORK/fa3.out" || fail "GOOD after TYPO: not 5 of 6"
ok_up "$WORK/fa4.out" --repos "$REPOS" --url "$BAD"
grep -q 'indexed: 5 of 7 configured repositories' "$WORK/fa4.out" || fail "GOOD plus TYPO: not 5 of 7"
grep -q 'NOT INDEXED: 2 of 7' "$WORK/fa4.out" || fail "GOOD plus TYPO: the missing ones are not counted"
grep -qF "urls/127.0.0.1:9/none  $BAD" "$WORK/fa4.out" || fail "GOOD plus TYPO: the unreachable URL is not named"
grep -q '^  NOT INDEXED: 2 (listed above)' "$WORK/fa4.out" || fail "GOOD plus TYPO: the banner does not repeat it"
T4="$(token_of "$WORK/fa4.out")"
[[ -n "$T4" ]] || fail "no token after a partial failure"
every_repo_answers "$T4"
# stop and start after the partial up: the unreachable URL is retried and
# named NOT INDEXED with its fetch error.
"${QS[@]}" stop >/dev/null
"${QS[@]}" start >"$WORK/fa4b.out" 2>&1 || { cat "$WORK/fa4b.out"; fail "start after a partial up did not go on"; }
cat "$WORK/fa4b.out"
grep -q 'NOT INDEXED: 2 of 7' "$WORK/fa4b.out" || fail "start: the missing ones are not counted"
grep -A1 -F "$BAD" "$WORK/fa4b.out" | grep 'fetch failed:' >/dev/null || fail "start: the reason for the unreachable URL is not its fetch error"
# A first start with only the unreachable URL.
"${QS[@]}" destroy --yes >/dev/null
T2=$SECONDS
refused_up "$WORK/fa5.out" --url "$BAD"
record "first start with only an unreachable URL: up refused after $((SECONDS - T2)) s, containers stopped"
echo "ok  first start and restarts: nothing served is refused; partial names what is missing"

step "destroy"
"${QS[@]}" destroy --yes
[[ -z "$(docker volume ls -q --filter "label=com.docker.compose.project=$P")" ]] || fail "a project volume is left"
LEFT="$(anon_left)"
[[ -z "$LEFT" ]] || fail "an anonymous volume was left: $(echo $LEFT)"
[[ -z "$(docker ps -aq --filter "label=com.docker.compose.project=$P")" ]] || fail "a container is left"
[[ ! -e "$XDG_CONFIG_HOME/lanternfish/quickstart-$P.token" && ! -e "$XDG_CONFIG_HOME/lanternfish/client.toml" &&
  ! -e "$XDG_CONFIG_HOME/lanternfish/quickstart-$P" ]] ||
  fail "destroy left the token file, client.toml or the project's own lfrg config"
echo "ok  no container, no named or anonymous volume left; token file and client.toml removed"

# The guard (no pull, nothing else touched) runs in cleanup.
finished=1
