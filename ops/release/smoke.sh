#!/usr/bin/env bash
# Container smoke test (design notes, not published), for a developer box
# with Docker (macOS Docker Desktop, context desktop-linux, or Linux):
#
#   ops/release/smoke.sh [--image lanternfish/daemon:TAG] [--keep-image]
#                        [--expect-arch amd64|arm64]
#
# 1. Build the image (unless --image names an existing lanternfish/* one).
# 2. Build the fixtures corpus (fixtures/make_fixtures.sh) into a volume
#    and serve it with `git daemon` from a second container of the same
#    image: a plain-git host on a private network, no host path involved.
# 3. check-config, then run all three roles in a hardened container:
#    read-only root, tmpfs /tmp (noexec), all capabilities dropped,
#    no-new-privileges, uid 10001, query port published on 127.0.0.1 only.
# 4. Query over HTTPS (in-process TLS with a throwaway self-signed
#    certificate made here with the host's openssl; threat model G1) with
#    static tokens: alice sees her granted private repo and the public one
#    and nothing else; bob sees only the public one; missing and unknown
#    tokens get 401; plaintext HTTP to the port gets no answer.
# 5. Check uid 10001, writes refused outside the data volume and /tmp, the
#    image HEALTHCHECK turns healthy, and a stop exits cleanly.
# 6. Remove every container, volume and network it made (and the image it
#    built unless --keep-image), and fail if anything that is not
#    lanternfish/* or lf-smoke-* changed.
#
# Architecture: the image's (docker image inspect) and its daemon binary's
# (ELF header, ops/release/elf-arch.sh) must agree, and equal
# --expect-arch when given. An image whose architecture is not the
# engine's runs under emulation; the verdict line then says "emulated",
# and timing failures in such a run are not findings. Which emulator is
# read from the run: "rosetta" when Rosetta's runtime is mapped into the
# emulated process, else "an emulator (not rosetta)" (qemu-user hides its
# own mappings, so qemu cannot be named from inside). Every container of
# the image is made with --platform linux/<its arch> --pull never.
#
# Waits (defaults as before; stretch them under emulation):
#   LF_SMOKE_ANSWER_TRIES     tries for the first answer (120; each up to
#                             21 s: a 20 s curl and a 1 s sleep)
#   LF_SMOKE_HEALTH_TRIES     1 s tries for `healthy` (30)
#   LF_SMOKE_HEALTH_TIMEOUT_S the container's --health-timeout (unset: the
#                             image's 5 s)
#
# Docker going away (a Docker Desktop VM restart, for one): the daemon is
# pinged, with a time limit (LF_SMOKE_PING_S, default 10 s), before the
# run, before every step and on every try of every wait. When it does not
# answer the run stops with "docker went away", skips the clean-up and the
# guard (they need docker), and says so; look for leftovers by hand then
# (docker ps -a). A run starts by removing the lf-smoke-* containers,
# volumes and network an interrupted run left, by their exact names, and
# refuses to start (exit 2) while one of those containers is running:
# another smoke is then in progress.
#
# Network: only localhost and the private Docker network, apart from the
# image build itself (base image pull, cargo fetch, apt-get).
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went

ROOT="$(cd "$(dirname "$0")/../.." && pwd -P)"
cd "$ROOT"

IMAGE="" KEEP_IMAGE=0 EXPECT_ARCH=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --image) IMAGE="$2"; shift ;;
    --keep-image) KEEP_IMAGE=1 ;;
    --expect-arch) [[ $# -ge 2 ]] || { echo "smoke.sh: --expect-arch needs amd64 or arm64" >&2; exit 2; }; EXPECT_ARCH="$2"; shift ;;
    -h|--help) sed -n '2,54p' "$0"; exit 0 ;;
    *) echo "smoke.sh: unknown argument $1" >&2; exit 2 ;;
  esac
  shift
done

case "$EXPECT_ARCH" in ""|amd64|arm64) ;; *) echo "smoke.sh: --expect-arch must be amd64 or arm64" >&2; exit 2 ;; esac
ANSWER_TRIES="${LF_SMOKE_ANSWER_TRIES:-120}"
HEALTH_TRIES="${LF_SMOKE_HEALTH_TRIES:-30}"
HEALTH_TIMEOUT="${LF_SMOKE_HEALTH_TIMEOUT_S:-}"
PING_S="${LF_SMOKE_PING_S:-10}"
for v in "$ANSWER_TRIES" "$HEALTH_TRIES" "$PING_S" ${HEALTH_TIMEOUT:+"$HEALTH_TIMEOUT"}; do
  [[ "$v" =~ ^[1-9][0-9]{0,4}$ ]] || { echo "smoke.sh: LF_SMOKE_* waits must be whole numbers from 1 to 99999, not '$v'" >&2; exit 2; }
done

P=lf-smoke
NET="$P-net" GITC="$P-git" DAEMON="$P-daemon" PROBE="$P-probe"
VOL_GIT="$P-repos" VOL_ETC="$P-etc" VOL_DATA="$P-data"
BUILT=0 EMULATED=""
[[ -n "$IMAGE" ]] || { IMAGE="lanternfish/daemon:smoke"; BUILT=1; }
case "$IMAGE" in lanternfish/*) ;; *) echo "smoke.sh: only lanternfish/* images" >&2; exit 2 ;; esac

# alive: the Docker daemon answers within PING_S seconds.
alive() {
  local pid n=0
  docker version --format '{{.Server.Version}}' >/dev/null 2>&1 &
  pid=$!
  while kill -0 "$pid" 2>/dev/null; do
    if [[ $n -ge $((PING_S * 4)) ]]; then
      kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
      return 1
    fi
    sleep 0.25; n=$((n + 1))
  done
  wait "$pid"
}
GONE="docker went away: the Docker daemon did not answer within ${PING_S}s (a Docker Desktop restart?); run smoke.sh again when it answers, it removes this run's lf-smoke-* objects first (check docker ps -a for anything else left)"
alive || { echo "smoke.sh: $GONE" >&2; echo "smoke.sh: FAIL" >&2; exit 1; }
# What an interrupted run left: its containers (stopped, after a VM
# restart; they were not started with --rm), volumes and network. A
# running one belongs to a smoke in progress, which is left alone.
for c in "$P-daemon" "$P-git" "$P-probe"; do
  if [[ "$(docker inspect -f '{{.State.Running}}' "$c" 2>/dev/null || true)" == true ]]; then
    echo "smoke.sh: another smoke is running ($c is up); nothing was removed; run this one when it has finished" >&2
    exit 2
  fi
done
docker rm -f -v "$P-daemon" "$P-git" "$P-probe" >/dev/null 2>&1 || true
docker volume rm "$P-repos" "$P-etc" "$P-data" >/dev/null 2>&1 || true
docker network rm "$P-net" >/dev/null 2>&1 || true

SNAP="$(mktemp -d "${TMPDIR:-/tmp}/lf-smoke.XXXXXX")"
snapshot() { # DIR
  # Others' containers by id, name, image and state; images, volumes and
  # networks by name. Ours (lanternfish/*, lf-smoke-*) are left out.
  docker ps -a --format '{{.ID}} {{.Names}} {{.Image}} {{.State}}' | grep -v " $P-" | sort >"$1/ps" || true
  docker images --format '{{.Repository}}:{{.Tag}} {{.ID}}' | grep -v '^lanternfish/' | sort >"$1/images" || true
  docker volume ls -q | grep -v "^$P-" | sort >"$1/volumes" || true
  docker network ls --format '{{.Name}}' | grep -v "^$P-" | sort >"$1/networks" || true
}
mkdir -p "$SNAP/before" "$SNAP/after"
snapshot "$SNAP/before"

# bash 3.2 (macOS /bin/bash) enters an EXIT trap with $?=0 after a set -u abort and exits 0;
# `finished` is set as the last line of the normal path so the trap can tell.
finished=0
cleanup() {
  local rc=$?
  set +e
  if ! alive; then
    echo "smoke.sh: $GONE" >&2
    echo "smoke.sh: clean-up and guard skipped (they need docker)" >&2
    rm -rf "$SNAP"
    echo "smoke.sh: FAIL${EMULATED}" >&2
    exit 1
  fi
  if [[ $rc -ne 0 ]] && docker inspect "$DAEMON" >/dev/null 2>&1; then
    echo "--- daemon log (last 40 lines) ---" >&2
    docker logs --tail 40 "$DAEMON" >&2
  fi
  docker rm -f -v "$DAEMON" "$GITC" "$PROBE" >/dev/null 2>&1
  docker volume rm "$VOL_GIT" "$VOL_ETC" "$VOL_DATA" >/dev/null 2>&1
  docker network rm "$NET" >/dev/null 2>&1
  if [[ $BUILT == 1 && $KEEP_IMAGE == 0 ]]; then
    docker image rm "$IMAGE" >/dev/null 2>&1
  fi
  snapshot "$SNAP/after"
  if ! alive; then
    echo "smoke.sh: $GONE" >&2
    echo "smoke.sh: clean-up and guard skipped (they need docker)" >&2
    rm -rf "$SNAP"
    echo "smoke.sh: FAIL${EMULATED}" >&2
    exit 1
  fi
  local changed=0
  for f in ps images volumes networks; do
    if ! diff -u "$SNAP/before/$f" "$SNAP/after/$f" >&2; then
      echo "smoke.sh: GUARD: non-lanternfish Docker $f changed" >&2
      changed=1
    fi
  done
  rm -rf "$SNAP"
  if [[ $rc -eq 0 && $changed -ne 0 ]]; then rc=1; fi
  if [[ $rc -eq 0 && $finished != 1 ]]; then rc=2; fi
  if [[ $rc -eq 0 ]]; then echo "smoke.sh: PASS${EMULATED}"; else echo "smoke.sh: FAIL${EMULATED}" >&2; fi
  exit $rc
}
trap cleanup EXIT

fail() { echo "smoke.sh: $*" >&2; exit 1; }
step() { alive || fail "$GONE"; echo "== $*"; }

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
    --load -t "$IMAGE" . >"$SNAP/build.log" 2>&1 || { tail -40 "$SNAP/build.log" >&2; fail "image build failed"; }
fi

step "image facts"
IMG_ARCH="$(docker image inspect -f '{{.Architecture}}' "$IMAGE")"
# Never a registry: the local image, for its own platform.
PULL=(--platform "linux/$IMG_ARCH" --pull never)
[[ "$(docker image inspect -f '{{.Config.User}}' "$IMAGE")" == "10001:10001" ]] || fail "image user is not 10001:10001"
docker run --rm "${PULL[@]}" --entrypoint /usr/bin/git "$IMAGE" --version
GITV="$(docker run --rm "${PULL[@]}" --entrypoint /usr/bin/git "$IMAGE" --version | sed 's/git version //')"
[[ "$(printf '%s\n%s\n' 2.46 "$GITV" | sort -V | head -1)" == 2.46 ]] || fail "git $GITV < 2.46 (MIN_GIT, R88)"
docker image inspect -f '{{.Size}}' "$IMAGE" | awk '{printf "image size: %.0f MB\n", $1/1e6}'

step "architecture"
# The binary is copied out of a created (never started) container and its
# ELF header read here: nothing of the image runs for this check.
docker create --name "$PROBE" "${PULL[@]}" "$IMAGE" >/dev/null
docker cp -q "$PROBE:/usr/local/bin/lanternfish-daemon" "$SNAP/probe-daemon" >/dev/null
docker rm -f -v "$PROBE" >/dev/null
BIN_ARCH="$(bash ops/release/elf-arch.sh "$SNAP/probe-daemon" || true)"
rm -f "$SNAP/probe-daemon"
case "$(docker version --format '{{.Server.Arch}}')" in
  arm64|aarch64) ENGINE_ARCH=arm64 ;;
  amd64|x86_64) ENGINE_ARCH=amd64 ;;
  *) ENGINE_ARCH=unknown ;;
esac
echo "image $IMG_ARCH, binary ${BIN_ARCH:-unknown}, engine $ENGINE_ARCH"
[[ -n "$BIN_ARCH" && "$BIN_ARCH" == "$IMG_ARCH" ]] ||
  fail "ARCH MISMATCH: the image says $IMG_ARCH, its lanternfish-daemon is ${BIN_ARCH:-not a 64-bit amd64 or arm64 ELF}"
[[ -z "$EXPECT_ARCH" || "$IMG_ARCH" == "$EXPECT_ARCH" ]] ||
  fail "ARCH MISMATCH: the image is $IMG_ARCH, --expect-arch $EXPECT_ARCH"
if [[ "$IMG_ARCH" != "$ENGINE_ARCH" ]]; then
  # How it is emulated, read at run time from an emulated process's own
  # mappings: Rosetta maps its runtime there; qemu-user hides itself, so
  # without Rosetta's mapping the emulator is not named (qemu, or another).
  # The run record names it by other means; it is never assumed.
  HOW="an emulator (not rosetta)"
  if docker run --rm "${PULL[@]}" --network none --entrypoint /bin/cat "$IMAGE" /proc/self/maps 2>/dev/null |
    grep -i rosetta >/dev/null; then
    HOW=rosetta
  fi
  EMULATED=" (emulated by $HOW: an $IMG_ARCH image on the $ENGINE_ARCH engine)"
  echo "emulated by $HOW: timing failures in this run are not findings"
fi

docker network create "$NET" >/dev/null
docker volume create "$VOL_GIT" >/dev/null
docker volume create "$VOL_ETC" >/dev/null
docker volume create "$VOL_DATA" >/dev/null

step "fixtures corpus -> $VOL_GIT"
# fixtures/ goes in through stdin (no bind mount of host paths).
COPYFILE_DISABLE=1 tar -C fixtures -cf - make_fixtures.sh |
  docker run --rm -i "${PULL[@]}" --user 0 --network none -v "$VOL_GIT:/srv/git" --entrypoint bash "$IMAGE" -c '
    set -euo pipefail
    mkdir -p /tmp/fx && tar -C /tmp/fx -xf -
    LANTERNFISH_GIT=/usr/bin/git bash /tmp/fx/make_fixtures.sh /srv/git >/dev/null
    chown -R 10001:10001 /srv/git
    ls /srv/git'

step "git daemon ($GITC)"
docker run -d --name "$GITC" "${PULL[@]}" --network "$NET" --read-only --cap-drop ALL \
  --security-opt no-new-privileges --user 10001:10001 \
  -v "$VOL_GIT:/srv/git:ro" --entrypoint /usr/bin/git "$IMAGE" \
  daemon --reuseaddr --export-all --base-path=/srv/git --listen=0.0.0.0 /srv/git >/dev/null

ALICE="alice-smoke-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"
BOB="bob-smoke-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"
OPS="ops-smoke-$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
hash() { printf '%s' "$1" | docker run --rm -i "${PULL[@]}" --network none "$IMAGE" token-hash; }
HA="$(hash "$ALICE")" HB="$(hash "$BOB")"

step "throwaway TLS certificate"
# Self-signed, one day, for 127.0.0.1 only; the key never leaves $SNAP
# and the data volume's config mount, and both are removed at the end.
command -v openssl >/dev/null || fail "openssl is needed for the throwaway certificate"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
  -subj "/CN=lf-smoke" -addext "subjectAltName=IP:127.0.0.1,DNS:localhost" \
  -keyout "$SNAP/tls.key" -out "$SNAP/tls.pem" >/dev/null 2>&1 || fail "openssl req failed"

step "config -> $VOL_ETC"
U="git://$GITC"
cat >"$SNAP/lanternfish.toml" <<EOF
data_dir = "/var/lib/lanternfish"
roles = ["sync", "index", "serve"]

[serve]
listen = "0.0.0.0:18765"
# Inside the container the listener is not loopback, so it terminates TLS
# (design notes, not published); static tokens additionally need the dev opt-in.
transport = "tls"
allow_dev_tokens_on_network = true
watch_current_s = 1

[serve.tls]
cert_file = "/etc/lanternfish/tls.pem"
key_file = "/etc/lanternfish/tls.key"

[ops]
listen = "0.0.0.0:18766"
token = "file:/etc/lanternfish/ops.token"
transport = "tls"

[auth]
mode = "static"
static_tokens = "/etc/lanternfish/tokens.json"

[perms]
repo_sweep_interval_s = 2
view_cache_ttl_s = 1

[sync]
min_interval_s = 1
max_interval_s = 5
tick_ms = 200

[index]
debounce_ms = 200
max_delay_s = 1
resync_s = 5
disk_floor_gb = 0

[[host]]
id = "local"
kind = "plain_git"
display = "fixtures"
base_url = "$U"
# The fixture host is a git daemon on the private Docker network: git://
# needs the explicit opt-in (threat model G11).
allow_insecure_git_protocol = true

[[host.repo]]
path = "alpha"
url = "$U/alpha.git"

[[host.repo]]
path = "alpha-fork"
url = "$U/alpha-fork.git"

[[host.repo]]
path = "edge"
url = "$U/edge.git"

[[host.repo]]
path = "vendorer"
url = "$U/vendorer.git"
visibility = "public"

[[principal]]
id = "alice"
display = "alice@example.test"

[[principal]]
id = "bob"
display = "bob@example.test"

[[grant]]
host = "local"
repo = "$U/alpha.git"
principals = ["alice"]

[[grant]]
host = "local"
repo = "$U/edge.git"
principals = ["alice"]
EOF
printf '{"tokens":[{"blake3":"%s","principal":{"id":"alice"}},{"blake3":"%s","principal":{"id":"bob"}}]}\n' \
  "$HA" "$HB" >"$SNAP/tokens.json"
printf '%s\n' "$OPS" >"$SNAP/ops.token"
COPYFILE_DISABLE=1 tar -C "$SNAP" -cf - lanternfish.toml tokens.json ops.token tls.pem tls.key |
  docker run --rm -i "${PULL[@]}" --user 0 --network none -v "$VOL_ETC:/etc/lanternfish" --entrypoint bash "$IMAGE" -c '
    set -euo pipefail
    tar -C /etc/lanternfish --no-same-owner -xf -
    chown 0:0 /etc/lanternfish/lanternfish.toml /etc/lanternfish/tls.pem
    chmod 0644 /etc/lanternfish/lanternfish.toml /etc/lanternfish/tls.pem
    chown 10001:10001 /etc/lanternfish/tokens.json /etc/lanternfish/ops.token /etc/lanternfish/tls.key
    chmod 0600 /etc/lanternfish/tokens.json /etc/lanternfish/ops.token /etc/lanternfish/tls.key'
rm -f "$SNAP/tokens.json" "$SNAP/ops.token" "$SNAP/tls.key"

RUNFLAGS=(
  "${PULL[@]}"
  --read-only --tmpfs /tmp:rw,nosuid,nodev,noexec,size=256m
  --cap-drop ALL --security-opt no-new-privileges --user 10001:10001
  --pids-limit 4096 --memory 2g
  -v "$VOL_DATA:/var/lib/lanternfish" -v "$VOL_ETC:/etc/lanternfish:ro"
)

step "check-config"
docker run --rm "${RUNFLAGS[@]}" --network none "$IMAGE" check-config --config /etc/lanternfish/lanternfish.toml

step "run ($DAEMON)"
docker run -d --name "$DAEMON" "${RUNFLAGS[@]}" --network "$NET" \
  --health-interval 2s --health-start-period 5s ${HEALTH_TIMEOUT:+--health-timeout "${HEALTH_TIMEOUT}s"} \
  -p 127.0.0.1::18765 "$IMAGE" >/dev/null
PORT="$(docker port "$DAEMON" 18765/tcp | sed -n 's/^127\.0\.0\.1://p' | sed -n 1p)"
[[ -n "$PORT" ]] || fail "no published query port"
Q="https://127.0.0.1:$PORT"
CA=(--cacert "$SNAP/tls.pem")

# repos TOKEN QUERY -> sorted distinct repo ids of an exhaustive search.
repos() {
  curl -sS "${CA[@]}" --max-time 20 -X POST "$Q/v1/tools/search_code" \
    -H "Authorization: Bearer $1" -H 'Content-Type: application/json' \
    -d "{\"query\": \"$2\", \"k\": null, \"mode\": \"files\", \"refs\": [\"refs/**\"]}" |
    python3 -I -c '
import json, sys
v = json.load(sys.stdin)
if "results" not in v:
    print("ERROR " + json.dumps(v)[:300]); sys.exit(0)
out = set()
def walk(x):
    if isinstance(x, list):
        for y in x: walk(y)
    elif isinstance(x, dict):
        if isinstance(x.get("repo"), str): out.add(x["repo"])
        for y in x.values(): walk(y)
walk(v["results"])
print(" ".join(sorted(out)))'
}
status() { curl -s "${CA[@]}" -o /dev/null -w '%{http_code}' --max-time 10 -X POST "$Q/v1/tools/search_code" "$@" \
  -H 'Content-Type: application/json' -d '{"query": "NewHttpClient"}'; }

step "wait for the first synced, indexed answer"
GOT=""
for _ in $(seq 1 "$ANSWER_TRIES"); do
  alive || fail "$GONE"
  GOT="$(repos "$ALICE" NewHttpClient 2>/dev/null || true)"
  [[ "$GOT" == "fixtures/alpha fixtures/vendorer" ]] && break
  sleep 1
done
[[ "$GOT" == "fixtures/alpha fixtures/vendorer" ]] || fail "alice NewHttpClient: got '$GOT'"

step "visibility"
check() { # WHO TOKEN QUERY WANT
  local got; got="$(repos "$2" "$3")"
  [[ "$got" == "$4" ]] || fail "$1 '$3': want '$4', got '$got'"
  echo "ok  $1 '$3' -> ${4:-<none>}"
}
check alice "$ALICE" THNN_CudaSpatialConvolution_updateOutput "fixtures/alpha"
check alice "$ALICE" CRLF_MARKER "fixtures/edge"
check bob "$BOB" NewHttpClient "fixtures/vendorer"
check bob "$BOB" THNN_CudaSpatialConvolution_updateOutput ""
check bob "$BOB" CRLF_MARKER ""
[[ "$(status)" == 401 ]] || fail "no token: not 401"
[[ "$(status -H "Authorization: Bearer not-a-token")" == 401 ]] || fail "unknown token: not 401"
[[ "$(status -H "Authorization: Bearer $OPS")" == 401 ]] || fail "ops token on the query listener: not 401"
echo "ok  missing, unknown and ops tokens -> 401"
PLAIN="$(curl -s -o /dev/null -w '%{http_code}' --max-time 10 -X POST "http://127.0.0.1:$PORT/v1/tools/search_code" \
  -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' -d '{"query": "NewHttpClient"}' || true)"
[[ "$PLAIN" != 200 ]] || fail "plaintext HTTP to the TLS listener answered 200"
echo "ok  plaintext HTTP to the TLS listener -> no answer ($PLAIN)"

step "container hardening"
[[ "$(docker exec "$DAEMON" id -u)" == 10001 ]] || fail "uid is not 10001"
for p in /etc/lanternfish/x /usr/local/bin/x /x /var/x; do
  if docker exec "$DAEMON" touch "$p" 2>/dev/null; then fail "write to $p succeeded"; fi
done
docker exec "$DAEMON" touch /var/lib/lanternfish/.smoke /tmp/.smoke
docker exec "$DAEMON" rm /var/lib/lanternfish/.smoke /tmp/.smoke
echo "ok  uid 10001; writes only under /var/lib/lanternfish and /tmp"

step "healthcheck"
H=""
for _ in $(seq 1 "$HEALTH_TRIES"); do
  alive || fail "$GONE"
  H="$(docker inspect -f '{{.State.Health.Status}}' "$DAEMON")"
  [[ "$H" == healthy ]] && break
  sleep 1
done
[[ "$H" == healthy ]] || fail "health: $H"
echo "ok  healthy"

step "stop"
docker stop -t 45 "$DAEMON" >/dev/null
CODE="$(docker inspect -f '{{.State.ExitCode}}' "$DAEMON")"
[[ "$CODE" == 0 ]] || fail "exit code after SIGTERM: $CODE"
echo "ok  clean stop (exit 0)"
finished=1
