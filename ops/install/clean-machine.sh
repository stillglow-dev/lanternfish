#!/usr/bin/env bash
# Clean-machine install tests of a release, before it is published:
#
#   ops/install/clean-machine.sh --release DIR [KEYS] host [--try]
#   ops/install/clean-machine.sh --release DIR [KEYS] container debian|ubuntu
#       [--platform linux/amd64|linux/arm64] [--buildx] [--no-try]
#       [--preload ARCHIVE]
#
# DIR    a release directory: MANIFEST and the files it lists (a workflow
#        artifact's release/, or release-finish.sh's OUT/release), with
#        MANIFEST.sig.
# KEYS   --allowed-signers FILE: check MANIFEST.sig against FILE (default
#        ops/release/allowed_signers, the release key); or
#        --throwaway-key: sign a copy of the MANIFEST with a key made for
#        this run and thrown away with it (an unsigned workflow artifact;
#        this tests the files, not the release signature).
#
# The release is served over HTTPS from 127.0.0.1 by a small Python server
# with a throwaway certificate (trusted through CURL_CA_BUNDLE only), and
# install.sh is filled for it (scripts/release-installer.sh --base-url
# https://127.0.0.1:PORT/v<version>, the same keys): the filled script
# differs from the published one only in that URL. The user under test then
# runs ops/install/clean-machine-steps.sh: the installer piped to sh, the
# client, lfrg --version, a re-run, --try on a fresh git repository with
# searches, uninstall, and nothing left in HOME (or in Docker).
#
# host       this machine, as a temporary HOME with a cleared environment
#            (env -i: HOME, TMPDIR, the system PATH). Without --try, the
#            client only, and no Docker is used. --try uses this machine's
#            Docker engine and is refused unless the engine is clean of
#            lanternfish: no image lanternfish/daemon:<version>, and no
#            container, volume or network named lanternfish-quickstart*
#            (the quick start's own names). Meant for a CI runner; on a
#            workstation run it without --try.
# container  a fresh Debian (trixie-slim) or Ubuntu (24.04) container, as
#            a new non-root user, with its own Docker engine: a privileged
#            docker:dind container this script makes, sharing its network
#            namespace and the user's home (a volume at the same path in
#            both, so the quick start's bind mounts resolve). The user's
#            docker is the static CLI and compose plugin of docker:cli. The
#            container gets curl, ca-certificates, openssh-client and git
#            from its distribution (the installer's prerequisites, and git
#            for the test repository). --platform runs the container (and
#            so the client) for another architecture under emulation; the
#            engine, and so the image the installer picks, stays the
#            machine's own. The box has no buildx, so --try builds with the
#            classic builder; --buildx also gives it docker:cli's buildx
#            plugin, so --try builds with buildx. --preload loads ARCHIVE
#            (`docker save` output, for example an earlier release's
#            image) into the nested engine before the steps, and checks at
#            the end that every image it holds is still there with the same
#            id. Every container and volume is named
#            lfcm-<pid>-<n>-* and removed at the end; the pulled images
#            (pinned by digest below) stay.
#
# Exit 0 when every check passed, 1 when one failed, 2 for a bad argument
# or a refused setup. Not part of the gate (it needs Docker for --try and
# containers); its Docker-free self-test is ops/install/clean-machine-test.sh.
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
export LC_ALL=C
ROOT="$(cd "$(dirname "$0")/../.." && pwd -P)"
STEPS="$ROOT/ops/install/clean-machine-steps.sh"
FILL="$ROOT/scripts/release-installer.sh"
# Images, pinned by index digest (multi-architecture).
DIND=docker:29-dind@sha256:ff6bd2b68a433ad63bb88db1db2087d0e6d1a5a913b3ca42dfe3cb3bd6475881
CLI=docker:29-cli@sha256:ecf051c00bf817e3c992848bfbf239024020e83198fad7a304f2f5cb329c361e
PY=python:3.13-alpine@sha256:b47659d21a60135f52f162f9a9234784dcef99bdbaf6cd57c8486bfd0eddb29d
DEBIAN=debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
UBUNTU=ubuntu:24.04@sha256:71ce974fca8456629225ce15108a7d8907a5a24da3afc1d45936d043dbf0d8eb

die2() { echo "clean-machine.sh: $*" >&2; exit 2; }
usage() { awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"; }
REL="" AS="" THROW=0 MODE="" DISTRO="" TRY="" PLATFORM="" BUILDX=0 PRELOAD=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --release) [[ $# -ge 2 ]] || die2 "--release needs a directory"; REL="$2"; shift ;;
    --allowed-signers) [[ $# -ge 2 ]] || die2 "--allowed-signers needs a file"; AS="$2"; shift ;;
    --throwaway-key) THROW=1 ;;
    --try) TRY=1 ;;
    --no-try) TRY=0 ;;
    --platform) [[ $# -ge 2 ]] || die2 "--platform needs linux/amd64 or linux/arm64"; PLATFORM="$2"; shift ;;
    --buildx) BUILDX=1 ;;
    --preload) [[ $# -ge 2 ]] || die2 "--preload needs an image archive"; PRELOAD="$2"; shift ;;
    -h|--help) usage; exit 0 ;;
    host) [[ -z "$MODE" ]] || die2 "one mode only"; MODE=host ;;
    container)
      [[ -z "$MODE" ]] || die2 "one mode only"; MODE=container
      [[ $# -ge 2 ]] || die2 "container needs debian or ubuntu"; DISTRO="$2"; shift ;;
    *) die2 "unknown argument: $1 (see --help)" ;;
  esac
  shift
done
[[ -n "$MODE" ]] || die2 "no mode: host or container debian|ubuntu (see --help)"
case "$DISTRO" in ''|debian|ubuntu) ;; *) die2 "container: debian or ubuntu, not $DISTRO" ;; esac
case "$PLATFORM" in ''|linux/amd64|linux/arm64) ;; *) die2 "--platform: linux/amd64 or linux/arm64" ;; esac
[[ "$MODE" == container || -z "$PLATFORM" ]] || die2 "--platform is for container mode"
[[ "$MODE" == container || "$BUILDX" == 0 ]] || die2 "--buildx is for container mode"
[[ "$MODE" == container || -z "$PRELOAD" ]] || die2 "--preload is for container mode"
[[ -z "$PRELOAD" || -f "$PRELOAD" ]] || die2 "--preload: no file $PRELOAD"
[[ "$MODE" == host || "$TRY" != 1 ]] || die2 "--try is the default in container mode (--no-try to skip it)"
[[ "$MODE" == container || "$TRY" != 0 ]] || die2 "--no-try is for container mode (host runs --try only when asked)"
[[ -n "$TRY" ]] || { if [[ "$MODE" == container ]]; then TRY=1; else TRY=0; fi; }
[[ "$THROW" == 0 || -z "$AS" ]] || die2 "--allowed-signers or --throwaway-key, not both"
[[ -n "$REL" && -f "$REL/MANIFEST" && ! -L "$REL/MANIFEST" ]] || die2 "--release: no MANIFEST in ${REL:-(none)}"
REL="$(cd "$REL" && pwd -P)"
head="$(head -1 "$REL/MANIFEST")"
[[ "$head" =~ ^lanternfish-release\ ([0-9]+\.[0-9]+\.[0-9]+)$ ]] || die2 "MANIFEST line 1 is not lanternfish-release X.Y.Z"
V="${BASH_REMATCH[1]}"
if [[ "$THROW" == 0 ]]; then
  [[ -f "$REL/MANIFEST.sig" ]] || die2 "no MANIFEST.sig in $REL (an unsigned artifact needs --throwaway-key)"
  AS="${AS:-$ROOT/ops/release/allowed_signers}"
  [[ -f "$AS" ]] || die2 "no allowed_signers file $AS"
fi
for t in python3 openssl ssh-keygen; do command -v "$t" >/dev/null 2>&1 || die2 "needs $t"; done
[[ "$MODE" == host && "$TRY" == 0 ]] || command -v docker >/dev/null 2>&1 || die2 "needs docker"
[[ "$(id -u)" != 0 || "$MODE" == container ]] || die2 "host mode: run as a user other than root (the installer refuses root)"

W="$(mktemp -d "${TMPDIR:-/tmp}/lfcm.XXXXXX")"
W="$(cd "$W" && pwd -P)"
N="lfcm-$$-$RANDOM"
SRV_PID="" MADE_CONTAINERS="" MADE_VOLUMES=""
cleanup() {
  local rc=$?
  [[ -z "$SRV_PID" ]] || { kill "$SRV_PID" 2>/dev/null; wait "$SRV_PID" 2>/dev/null; } || true
  for c in $MADE_CONTAINERS; do docker rm -f -v "$c" >/dev/null 2>&1 || true; done
  for v in $MADE_VOLUMES; do docker volume rm "$v" >/dev/null 2>&1 || true; done
  chmod -R u+rwX "$W" 2>/dev/null || true
  rm -rf "$W"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# --- the release, served -----------------------------------------------------
www="$W/www"
mkdir -p "$www/v$V" "$W/ca" "$W/keys"
chmod 700 "$W/keys"
names="$(sed 1d "$REL/MANIFEST" | awk '{ print $2 }')"
for n in $names; do
  [[ "$n" =~ ^[A-Za-z0-9][A-Za-z0-9._+-]*$ ]] || die2 "MANIFEST names an unexpected file: $n"
  [[ -f "$REL/$n" && ! -L "$REL/$n" ]] || die2 "$REL/$n is listed in MANIFEST but missing"
  cp "$REL/$n" "$www/v$V/$n"
done
cp "$REL/MANIFEST" "$www/v$V/MANIFEST"
if [[ "$THROW" == 1 ]]; then
  ssh-keygen -q -t ed25519 -N '' -C clean-machine-throwaway -f "$W/keys/k" </dev/null
  AS="$W/keys/allowed_signers"
  printf 'release@lanternfish.io namespaces="lanternfish-release,lanternfish-installer" %s\n' \
    "$(cut -d' ' -f1,2 "$W/keys/k.pub")" >"$AS"
  ssh-keygen -Y sign -f "$W/keys/k" -n lanternfish-release "$www/v$V/MANIFEST" </dev/null >/dev/null 2>&1 ||
    die2 "could not sign with the throwaway key"
  rm -f "$W/keys/k"
  echo "clean-machine.sh: the MANIFEST is signed with a throwaway key for this run (the files are tested, not the release signature)"
else
  cp "$REL/MANIFEST.sig" "$www/v$V/MANIFEST.sig"
  ssh-keygen -Y verify -f "$AS" -I release@lanternfish.io -n lanternfish-release \
    -s "$www/v$V/MANIFEST.sig" <"$www/v$V/MANIFEST" >/dev/null ||
    { echo "clean-machine.sh: MANIFEST.sig does not verify against $AS" >&2; exit 1; }
fi
(cd "$W/ca" && openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -pkeyopt ec_param_enc:named_curve -nodes \
  -keyout key.pem -out cert.pem -days 2 -subj /CN=127.0.0.1 \
  -addext "subjectAltName=IP:127.0.0.1" >/dev/null 2>&1) || die2 "openssl could not make a certificate"
chmod 644 "$W/ca/key.pem"  # read by the server container's user; thrown away with W

# server.py ROOT CERT KEY PORT PORTFILE LIMIT: HTTPS on 127.0.0.1, files only.
# As in ops/release/homebrew-check.sh: the loop that accepts connections waits
# for no client. The handshake is made in the connection's own thread, and a
# client that keeps the server waiting for LIMIT seconds is dropped.
cat >"$W/server.py" <<'EOF'
import functools, http.server, socketserver, ssl, sys
root, cert, key, port, portfile, limit = sys.argv[1:7]
class H(http.server.SimpleHTTPRequestHandler):
    timeout = float(limit)
    def setup(self):
        self.request.settimeout(self.timeout)
        self.request.do_handshake()
        super().setup()
    def log_message(self, *a):
        pass
    def list_directory(self, path):
        self.send_error(404)
# http.server looks up the name of its address, which can take longer than the
# wait for the port. No name is used here.
class Server(http.server.ThreadingHTTPServer):
    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]
srv = Server(("127.0.0.1", int(port)), functools.partial(H, directory=root))
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(cert, key)
srv.socket = ctx.wrap_socket(srv.socket, server_side=True, do_handshake_on_connect=False)
with open(portfile, "w") as f:
    f.write("%d\n" % srv.server_address[1])
srv.serve_forever()
EOF

fill() { # PORT: install.sh for https://127.0.0.1:PORT/v<V>
  bash "$FILL" --version "$V" --out "$www/install.sh" --base-url "https://127.0.0.1:$1/v$V" \
    --allowed-signers "$AS" >"$W/fill.log" 2>&1 || { cat "$W/fill.log" >&2; die2 "release-installer.sh refused"; }
}

# --- host ----------------------------------------------------------------------
if [[ "$MODE" == host ]]; then
  python3 -I "$W/server.py" "$www" "$W/ca/cert.pem" "$W/ca/key.pem" 0 "$W/port" 30 2>"$W/server.log" &
  SRV_PID=$!
  for _ in $(seq 1 100); do
    [[ ! -s "$W/port" ]] && kill -0 "$SRV_PID" 2>/dev/null || break # it has ended: nothing to wait for
    sleep 0.1
  done
  [[ -s "$W/port" ]] || { cat "$W/server.log" >&2; die2 "the local HTTPS server did not start"; }
  PORT="$(cat "$W/port")"
  fill "$PORT"
  upath=/usr/bin:/bin:/usr/sbin:/sbin
  denv=()
  if [[ "$TRY" == 1 ]]; then
    D="$(command -v docker)"
    docker version >/dev/null 2>&1 || die2 "the Docker engine does not answer"
    # Loaded, not loaded, or unknown: an inspect that fails for any reason
    # but "No such image" is not taken for a clean engine (the steps
    # remove that name at the end).
    # (Standard error only: docker prints an empty line on standard output
    # for an image it does not hold.)
    if ierr="$(docker image inspect --format '{{.Id}}' "lanternfish/daemon:$V" 2>&1 >/dev/null)"; then
      die2 "not a clean machine: lanternfish/daemon:$V is already loaded (run without --try here)"
    fi
    case "$ierr" in
      "Error response from daemon: No such image: lanternfish/daemon:$V" | "Error: No such image: lanternfish/daemon:$V") ;;
      *) die2 "could not tell whether lanternfish/daemon:$V is loaded: docker image inspect gave '$ierr'" ;;
    esac
    dls="$(docker ps -a --format '{{.Names}}' && docker volume ls --format '{{.Name}}' && docker network ls --format '{{.Name}}')" ||
      die2 "could not list Docker's containers, volumes and networks: $dls"
    left="$(printf '%s\n' "$dls" | grep '^lanternfish-quickstart' || true)"
    [[ -z "$left" ]] || die2 "not a clean machine: Docker holds a quick start ($(echo $left)); run without --try here"
    upath="$(dirname "$D"):$upath"
    # The temporary HOME has no docker config: name the engine the caller uses.
    DH="${DOCKER_HOST:-$(docker context inspect --format '{{.Endpoints.docker.Host}}' 2>/dev/null || true)}"
    [[ -z "$DH" ]] || denv=("DOCKER_HOST=$DH")
    # Nor does it have docker's CLI plugins: Docker Desktop's docker finds
    # compose and buildx only in the configuration directory's
    # cli-plugins (on Linux, the packages put them in a system directory
    # too). A docker configuration of its own, outside the HOME under
    # test, links the caller's.
    CP="${DOCKER_CONFIG:-$HOME/.docker}/cli-plugins"
    if [[ -d "$CP" ]]; then
      mkdir "$W/docker-config" && ln -s "$CP" "$W/docker-config/cli-plugins" ||
        die2 "could not make a docker configuration for the test"
      denv+=("DOCKER_CONFIG=$W/docker-config")
    fi
  fi
  mkdir -p "$W/home" "$W/tmp"
  echo "clean-machine.sh: host $(uname -s)/$(uname -m), release $V, $([[ "$TRY" == 1 ]] && echo "with --try" || echo "client only")"
  rc=0
  env -i HOME="$W/home" TMPDIR="$W/tmp" PATH="$upath" LC_ALL=C CURL_CA_BUNDLE="$W/ca/cert.pem" \
    ${denv[@]+"${denv[@]}"} /bin/sh "$STEPS" "https://127.0.0.1:$PORT" "$V" "$TRY" </dev/null || rc=$?
  [[ "$rc" == 0 ]] || exit 1
  exit 0
fi

# --- container -------------------------------------------------------------------
case "$DISTRO" in debian) IMG="$DEBIAN" ;; ubuntu) IMG="$UBUNTU" ;; esac
ENGINE_ARCH="$(docker version --format '{{.Server.Arch}}')" || die2 "the Docker engine does not answer"
case "$ENGINE_ARCH" in amd64|arm64) ;; *) die2 "engine architecture $ENGINE_ARCH (amd64 or arm64 only)" ;; esac
PLATFORM="${PLATFORM:-linux/$ENGINE_ARCH}"
echo "clean-machine.sh: container $DISTRO ($PLATFORM), engine linux/$ENGINE_ARCH, release $V, $([[ "$TRY" == 1 ]] && echo "with --try" || echo "client only")$([[ "$BUILDX" == 1 ]] && echo ", buildx" || echo ", no buildx (the classic builder)")"
dk() { docker "$@" >>"$W/setup.log" 2>&1 || { tail -30 "$W/setup.log" >&2; die2 "setup failed: docker $1 $2"; }; }
MADE_VOLUMES="$N-home $N-run"
dk volume create "$N-home"
dk volume create "$N-run"
MADE_CONTAINERS="$N-box $N-www $N-engine $N-cli"
dk run -d --privileged --name "$N-engine" -e DOCKER_TLS_CERTDIR= \
  -v "$N-home:/home/tester" -v "$N-run:/run/lfcm" "$DIND" dockerd --host=unix:///run/lfcm/docker.sock
up=0
for _ in $(seq 1 60); do
  if docker exec "$N-engine" docker -H unix:///run/lfcm/docker.sock version >/dev/null 2>&1; then up=1; break; fi
  sleep 1
done
[[ "$up" == 1 ]] || { docker logs "$N-engine" 2>&1 | tail -20 >&2; die2 "the nested Docker engine did not start"; }
dk exec "$N-engine" chmod 666 /run/lfcm/docker.sock
pre_ids=""
if [[ -n "$PRELOAD" ]]; then
  docker exec -i "$N-engine" docker -H unix:///run/lfcm/docker.sock load <"$PRELOAD" >>"$W/setup.log" 2>&1 ||
    { tail -10 "$W/setup.log" >&2; die2 "--preload: the nested engine could not load $PRELOAD"; }
  pre_ids="$(docker exec "$N-engine" docker -H unix:///run/lfcm/docker.sock image ls --no-trunc --format '{{.Repository}}:{{.Tag}} {{.ID}}' | sort)"
  echo "clean-machine.sh: preloaded into the nested engine: $(echo $pre_ids)"
fi
dk run -d --name "$N-www" --network "container:$N-engine" -v "$www:/srv:ro" -v "$W/ca:/ca:ro" \
  -v "$W/server.py:/server.py:ro" "$PY" python3 -I /server.py /srv /ca/cert.pem /ca/key.pem 8443 /tmp/port 30
fill 8443
dk run -d --name "$N-box" --platform "$PLATFORM" --network "container:$N-engine" \
  -v "$N-home:/home/tester" -v "$N-run:/run/lfcm" "$IMG" sleep infinity
# The user's docker: the static CLI and compose plugin, for the box's platform.
dk create --platform "$PLATFORM" --name "$N-cli" "$CLI"
mkdir -p "$W/cli"
dk cp "$N-cli:/usr/local/bin/docker" "$W/cli/docker"
dk cp "$N-cli:/usr/local/libexec/docker/cli-plugins/docker-compose" "$W/cli/docker-compose"
[[ "$BUILDX" == 0 ]] || dk cp "$N-cli:/usr/local/libexec/docker/cli-plugins/docker-buildx" "$W/cli/docker-buildx"
dk rm -f "$N-cli"
dk exec "$N-box" mkdir -p /usr/local/libexec/docker/cli-plugins /usr/local/lib/lfcm
dk cp "$W/cli/docker" "$N-box:/usr/local/bin/docker"
dk cp "$W/cli/docker-compose" "$N-box:/usr/local/libexec/docker/cli-plugins/docker-compose"
[[ "$BUILDX" == 0 ]] || dk cp "$W/cli/docker-buildx" "$N-box:/usr/local/libexec/docker/cli-plugins/docker-buildx"
dk cp "$STEPS" "$N-box:/usr/local/lib/lfcm/steps.sh"
dk cp "$W/ca/cert.pem" "$N-box:/usr/local/lib/lfcm/ca.pem"
dk exec "$N-box" sh -c '
  set -e
  chown -R root:root /usr/local/bin/docker /usr/local/libexec/docker /usr/local/lib/lfcm
  chmod 755 /usr/local/bin/docker /usr/local/libexec/docker/cli-plugins/*
  chmod 644 /usr/local/lib/lfcm/steps.sh /usr/local/lib/lfcm/ca.pem
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y -qq --no-install-recommends curl ca-certificates openssh-client git >/dev/null
  useradd -M -d /home/tester -u 1500 -s /bin/sh tester
  chown tester:tester /home/tester
  chmod 755 /home/tester'
served=0
for _ in $(seq 1 30); do
  if docker exec "$N-box" curl -fsS --cacert /usr/local/lib/lfcm/ca.pem -o /dev/null https://127.0.0.1:8443/install.sh >/dev/null 2>&1; then
    served=1; break
  fi
  sleep 1
done
[[ "$served" == 1 ]] || { docker logs "$N-www" 2>&1 | tail -20 >&2; die2 "the HTTPS server in $N-www does not answer"; }
rc=0
docker exec -u tester -w /home/tester -e HOME=/home/tester -e PATH=/usr/local/bin:/usr/bin:/bin \
  -e DOCKER_HOST=unix:///run/lfcm/docker.sock -e CURL_CA_BUNDLE=/usr/local/lib/lfcm/ca.pem -e LC_ALL=C \
  "$N-box" sh /usr/local/lib/lfcm/steps.sh https://127.0.0.1:8443 "$V" "$TRY" </dev/null || rc=$?
if [[ -n "$pre_ids" ]]; then
  now="$(docker exec "$N-engine" docker -H unix:///run/lfcm/docker.sock image ls --no-trunc --format '{{.Repository}}:{{.Tag}} {{.ID}}' | sort)"
  if [[ -z "$(comm -23 <(printf '%s\n' "$pre_ids") <(printf '%s\n' "$now"))" ]]; then
    echo "ok   the preloaded images are still there, with the same ids"
  else
    echo "FAIL the preloaded images are still there, with the same ids: $(comm -23 <(printf '%s\n' "$pre_ids") <(printf '%s\n' "$now") | tr '\n' ' ')"
    rc=1
  fi
fi
[[ "$rc" == 0 ]] || exit 1
exit 0
