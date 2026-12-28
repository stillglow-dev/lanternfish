#!/usr/bin/env bash
# Tests of the site installer, ops/install/install.sh.in, and its fill
# step, scripts/release-installer.sh.
#
# Everything is local. Releases are fixtures made here: fake client,
# quick-start and server archives, a MANIFEST signed with throwaway keys
# made in a temporary directory (ssh-keygen -Y). They are served over
# HTTPS from 127.0.0.1 by a small Python server, with a throwaway
# certificate that curl trusts through CURL_CA_BUNDLE. Each scenario is
# its own base URL, written into its own filled script by the fill step:
# the filled script has no test switch of any kind. Docker is a fake
# `docker` on the caller's PATH, with a fake engine (its images and tags
# are files under $TMP/engine/<home>): it records every call, each image
# build's context, environment and PATH, and can fail a build the ways a
# real one fails. The fake quick-start script records how it was run.
# Nothing runs against a real Docker engine, the real HOME or the network.
#
# The installer runs under every POSIX shell found here: /bin/sh, dash,
# bash --posix and busybox sh, both as `sh install.sh ...` and piped
# (`cat install.sh | sh -s -- ...`, as from curl). Every run gets a fresh
# temporary HOME and a cleared environment (env -i). Each shell is a run of
# this script of its own (--shell), with its own fixtures, servers and
# ports; without an argument the runs go side by side, and their output
# follows one after another when each has ended.
#
# Needs python3, openssl, /usr/bin/curl and /usr/bin/ssh-keygen.
# Usage: ops/install/install-test.sh [--quick] [--shell SHELL] [--part PART]
#   --quick         /bin/sh only
#   --shell SHELL   one of the shells above, as it is named in the output
#                   ("/bin/busybox sh")
#   --part PART     only this part of each shell's tests: install, signals (and
#                   an output that is gone) or rest; the parts and the shells
#                   can run at the same time
set -euo pipefail
for v in $(compgen -e); do
  case "$v" in
    LF_*|LANTERNFISH_*|DOCKER_*|XDG_*|CURL_*|SSL_CERT_*|SSH_AUTH_SOCK|SSH_AGENT_PID|BASH_ENV|ENV|CDPATH|*_proxy|*_PROXY)
      unset "$v" 2>/dev/null || true ;;
  esac
done
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/../.." && pwd -P)"
TPL="$ROOT/ops/install/install.sh.in"
FILL="$ROOT/scripts/release-installer.sh"
QUICK=0 ONLY='' PART=''
while [ "$#" -gt 0 ]; do
  case "$1" in
    --quick) QUICK=1 ;;
    --shell) ONLY="${2:?--shell needs a shell}"; shift ;;
    --part)
      case "${2:-}" in install | signals | rest) PART="$2" ;; *) echo "install-test.sh: --part install, signals or rest" >&2; exit 2 ;; esac
      shift ;;
    *) echo "install-test.sh: unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done
SHELLS=()
[ -x /bin/sh ] && SHELLS+=("/bin/sh")
for d in /bin/dash /usr/bin/dash; do
  if [ -x "$d" ]; then SHELLS+=("$d"); break; fi
done
[ -x /bin/bash ] && SHELLS+=("/bin/bash --posix")
[ -x /bin/busybox ] && SHELLS+=("/bin/busybox sh")
if [ -n "$ONLY" ]; then
  for d in "${SHELLS[@]}"; do [ "$d" != "$ONLY" ] || { SHELLS=("$d"); d=""; break; }; done
  [ -z "$d" ] || { echo "install-test.sh: not a shell to test here: $ONLY" >&2; exit 2; }
elif [ "$QUICK" = 1 ]; then
  SHELLS=("/bin/sh")
fi

for t in python3 openssl; do
  command -v "$t" >/dev/null 2>&1 || { echo "install-test.sh: needs $t" >&2; exit 1; }
done
for t in /usr/bin/curl /usr/bin/ssh-keygen; do
  [ -x "$t" ] || { echo "install-test.sh: needs $t" >&2; exit 1; }
done
# DFL CMD...: CMD with INT, TERM, HUP and QUIT (and SIGPIPE, SIGXFSZ, which
# python ignores) at their defaults. A shell started with a signal ignored
# (a suite run in the background, under nohup, by a CI runner) cannot trap
# it, and passes the ignore on: the interrupt tests start the installer
# through this, so they send what a terminal would.
DFL=(python3 -I -c 'import os, signal, sys
for s in ("SIGINT", "SIGTERM", "SIGHUP", "SIGQUIT", "SIGPIPE", "SIGXFSZ"):
    signal.signal(getattr(signal, s), signal.SIG_DFL)
os.execvp(sys.argv[1], sys.argv[1:])')
if [ "$(id -u)" = 0 ]; then
  echo "install-test.sh: run as a user other than root (the installer refuses root)" >&2
  exit 1
fi

# Stopped, a run ends what it started and waits for it before it removes its
# directory: one that still ran would write there. A second signal must not cut
# that short. KILL for its own jobs, which keep nothing (and may have been
# started with TERM ignored); TERM for the runs below, which have jobs too.
TMP="" STOP=KILL
[ "${#SHELLS[@]}" -eq 1 ] || STOP=TERM
cleanup() {
  trap '' INT TERM HUP
  local p
  for p in $(jobs -pr); do
    kill "-$STOP" -- "-$p" 2>/dev/null || kill "-$STOP" "$p" 2>/dev/null || true
  done
  wait 2>/dev/null || true
  [ -n "$TMP" ] || return 0
  chmod -R u+rwX "$TMP" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT
trap 'trap "" INT TERM HUP; exit 130' INT
trap 'trap "" INT TERM HUP; exit 143' TERM HUP
TMP="$(mktemp -d "${TMPDIR:-/tmp}/install-test.XXXXXXXX")"
[ -d "$TMP" ] || exit 1
TMP="$(cd "$TMP" && pwd -P)"
if [ "${#SHELLS[@]}" -gt 1 ]; then
  # One run of this script for each shell, with its directory in this one's.
  # Every one of them must end with 0 and have reached its last line, which
  # says that none of its checks failed.
  RUNS=()
  for n in "${!SHELLS[@]}"; do
    TMPDIR="$TMP" "${DFL[@]}" bash "$ROOT/ops/install/install-test.sh" --shell "${SHELLS[$n]}" ${PART:+--part "$PART"} >"$TMP/$n.out" 2>&1 </dev/null &
    RUNS+=("$!")
  done
  BAD=""
  for n in "${!SHELLS[@]}"; do
    wait "${RUNS[$n]}" && rc=0 || rc=$?
    cat "$TMP/$n.out"
    [ "$rc" = 0 ] && grep -q "^install-test.sh: [1-9][0-9]* checks, 0 failed (shells: ${SHELLS[$n]})\$" "$TMP/$n.out" ||
      BAD="$BAD, ${SHELLS[$n]} (exit $rc)"
  done
  if [ -n "$BAD" ]; then echo "install-test.sh: FAILED under ${BAD#, }"; exit 1; fi
  echo "install-test.sh: passed under all ${#SHELLS[@]} shells"
  exit 0
fi
FAILS=0 CHECKS=0

check() { # name, wanted exit, got exit, output, pattern the output must hold
  CHECKS=$((CHECKS + 1))
  if [ "$2" != "$3" ] || ! grep -q -- "$5" <<<"$4"; then
    echo "FAIL $1: exit $3 (wanted $2), output:"
    printf '%s\n' "$4" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  else
    echo "ok   $1"
  fi
}
truth() { # name, condition result (0 = ok)
  CHECKS=$((CHECKS + 1))
  if [ "$2" = 0 ]; then echo "ok   $1"; else echo "FAIL $1"; FAILS=$((FAILS + 1)); fi
}
sha() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }

V=0.2.0 V3=0.3.0
C=0123456789abcdef0123456789abcdef01234567
BASEREF="$(cat "$ROOT/ops/release/runtime.digest")"
mkdir -p "$TMP/keys" "$TMP/www" "$TMP/s" "$TMP/h" "$TMP/t" "$TMP/cwd" "$TMP/fakebin" "$TMP/ca"

# --- keys: primary and backup are listed; wrong is not ---------------------
K="$TMP/keys"
for k in primary backup wrong; do
  /usr/bin/ssh-keygen -q -t ed25519 -N '' -C '' -f "$K/$k"
done
aline() { printf 'release@lanternfish.io namespaces="lanternfish-release,lanternfish-installer" %s\n' "$(cut -d' ' -f1,2 "$K/$1.pub")"; }
{ echo "# test keys"; aline primary; aline backup; } >"$K/allowed_signers"
aline primary >"$K/primary_only"

# --- TLS: a throwaway certificate for 127.0.0.1 ----------------------------
(cd "$TMP/ca" && openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -pkeyopt ec_param_enc:named_curve -nodes \
  -keyout key.pem -out cert.pem -days 2 -subj /CN=127.0.0.1 \
  -addext "subjectAltName=IP:127.0.0.1" >/dev/null 2>&1) || { echo "install-test.sh: openssl could not make a certificate" >&2; exit 1; }

# --- fixture releases --------------------------------------------------------
# mkrel.py OUT VERSION [OPTION VALUE]...: a release directory. Options:
#   client-hostile KIND, qs-hostile KIND   symlink dotdot abs second hardlink device
#   qs-stamp VER      the version quickstart.sh is stamped with
#   manifest-version VER   line 1 of the MANIFEST
#   base REF          the Debian base the server archives' Dockerfile names
#                     (the test passes ops/release/runtime.digest)
#   server-hostile KIND   as client-hostile, for the server archives
#   no-server ARCH    leave that server archive out of the release
#   no-dockerfile 1   server archives without their Dockerfile
#   df-version VER    the version their Dockerfile is stamped with
#   df-base REF       the base their Dockerfile names
#   df-from LINE      their FROM line (default FROM ${RUNTIME})
#   df-extra LINES    lines added at their end ("|" between lines)
#   df-commit C       the commit their Dockerfile names
#   df-epoch E        its source date (none: no such line)
#   with-image 1      also list image archives (an offline hand-over)
#   big-server 1      2 MiB of padding in the server archives (the slow scenario)
cat >"$TMP/mkrel.py" <<'EOF'
import gzip, hashlib, io, os, sys, tarfile
out, ver = sys.argv[1], sys.argv[2]
opt = dict(zip(sys.argv[3::2], sys.argv[4::2]))
os.makedirs(out, exist_ok=True)
TARGETS = ["aarch64-apple-darwin", "x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"]

def targz(path, top, files, hostile=None):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.GNU_FORMAT) as t:
        def add(name, data=None, mode=0o644, kind=None, link=""):
            i = tarfile.TarInfo(name); i.mtime = 0; i.mode = mode
            if kind is not None:
                i.type = kind; i.linkname = link; t.addfile(i)
            elif data is None:
                i.type = tarfile.DIRTYPE; i.mode = 0o755; t.addfile(i)
            else:
                i.size = len(data); t.addfile(i, io.BytesIO(data))
        dirs = sorted({top} | {top + "/" + n.rsplit("/", 1)[0] for n in files if "/" in n})
        for d in dirs:
            add(d)
        for n, (data, mode) in sorted(files.items()):
            add(top + "/" + n, data, mode)
        if hostile == "symlink":
            add(top + "/bin/evil", kind=tarfile.SYMTYPE, link="/etc/passwd")
        elif hostile == "dotdot":
            add(top + "/../../evil-dotdot", b"x\n")
        elif hostile == "abs":
            add("/tmp/evil-abs-" + str(os.getpid()), b"x\n")
        elif hostile == "second":
            add("other-top")
            add("other-top/x", b"x\n")
        elif hostile == "hardlink":
            # a hard link to a file of the archive itself: it extracts as a
            # plain file, so only the listing check can refuse it
            add(top + "/bin/hl", kind=tarfile.LNKTYPE, link=top + "/LICENSE")
        elif hostile == "device":
            add(top + "/bin/dev", kind=tarfile.CHRTYPE)
    with open(path, "wb") as f:
        with gzip.GzipFile(fileobj=f, mode="wb", mtime=0) as gz:
            gz.write(buf.getvalue())

names = []
for tg in TARGETS:
    top = "lanternfish-client-%s-%s" % (ver, tg)
    lfrg = ("#!/bin/sh\necho \"lfrg %s %s $*\"\n" % (ver, tg)).encode()
    targz(os.path.join(out, top + ".tar.gz"), top,
          {"bin/lfrg": (lfrg, 0o755), "LICENSE": (b"license\n", 0o644), "NOTICE": (b"notice\n", 0o644)},
          opt.get("client-hostile"))
    names.append(top + ".tar.gz")

stamp = opt.get("qs-stamp", ver)
qs = r'''#!/usr/bin/env bash
# fake quickstart.sh: records how it was run
LF_VERSION_DEFAULT="%s"
log="$HOME/qs.log"
stdin="$(cat)"
{
  printf 'run %%s\n' "$*"
  printf 'path %%s\n' "$PATH"
  printf 'lf_image %%s\n' "${LF_IMAGE-unset}"
  printf 'lf_image_dir %%s\n' "${LF_IMAGE_DIR-unset}"
  printf 'ddp %%s\n' "${DOCKER_DEFAULT_PLATFORM-unset}"
  printf 'stdin %%s\n' "${#stdin}"
  printf 'docker %%s\n' "$(command -v docker)"
  printf 'cmd %%s\n' "${LF_QUICKSTART_CMD-unset}"
  printf 'lfrg %%s\n' "${LF_LFRG-unset}"
} >>"$log"
docker version --format '{{.Server.Version}}' >/dev/null || { echo "fake quickstart: no docker" >&2; exit 4; }
st="${LF_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/lanternfish-quickstart}/${LF_PROJECT:-lanternfish-quickstart}"
case "${1:-}" in
  up)
    shift; port=8765
    while [ $# -gt 0 ]; do case "$1" in --port) port="$2"; shift ;; esac; shift; done
    mkdir -p "$st"; printf 'port=%%s\n' "$port" >"$st/args"
    echo "fake quickstart: up"
    echo "  claude mcp add lanternfish -- ${LF_LFRG:-lfrg} mcp"
    [ -z "${FQ_UP_SLEEP:-}" ] || sleep "$FQ_UP_SLEEP"
    exit "${FQ_UP_RC:-0}" ;;
  destroy) rm -rf "$st"; echo "fake quickstart: destroyed" ;;
  *) echo "fake quickstart: $*" ;;
esac
''' % stamp
qtop = "lanternfish-quickstart-%s" % ver
targz(os.path.join(out, qtop + ".tar.gz"), qtop,
      {"quickstart.sh": (qs.encode(), 0o755), "compose.yaml": (b"services: {}\n", 0o644),
       "operator-guide.md": (b"# guide\n", 0o644), "LICENSE": (b"license\n", 0o644),
       "NOTICE": (b"notice\n", 0o644)}, opt.get("qs-hostile"))
names.append(qtop + ".tar.gz")

COMMIT = "0123456789abcdef0123456789abcdef01234567"
for tg, arch in (("x86_64-unknown-linux-gnu", "amd64"), ("aarch64-unknown-linux-gnu", "arm64")):
    if opt.get("no-server") == arch:
        continue
    top = "lanternfish-%s-%s" % (ver, tg)
    epoch = opt.get("df-epoch", "1765000000")
    df = ("# the runtime Dockerfile, stamped\nARG RUNTIME=%s\n%s\n%s"
          "ARG LANTERNFISH_GIT_COMMIT=%s\nARG LF_VERSION=%s\n"
          "RUN true\n%s" % (opt.get("df-base", opt["base"]), opt.get("df-from", "FROM ${RUNTIME}"),
                            "" if epoch == "none" else "ARG SOURCE_DATE_EPOCH=%s\n" % epoch,
                            opt.get("df-commit", COMMIT), opt.get("df-version", ver),
                            opt.get("df-extra", "").replace("|", "\n"))).encode()
    files = {"lanternfish-daemon": (("#!/bin/sh\necho daemon %s\n" % arch).encode(), 0o755),
             "lanternfish": (("#!/bin/sh\necho cli %s\n" % arch).encode(), 0o755),
             "LICENSE": (b"license\n", 0o644), "NOTICE": (b"notice\n", 0o644),
             "THIRD-PARTY-LICENSES.md": (b"third\n", 0o644), "THIRD-PARTY-LICENSE-TEXTS.txt": (b"texts\n", 0o644),
             "gitconfig": (b"[core]\n", 0o644), "reference-config.md": (b"ref\n", 0o644),
             "operator-guide.md": (b"guide\n", 0o644), "lanternfish.service": (b"[Unit]\n", 0o644),
             "ops/quickstart/quickstart.sh": (b"#!/usr/bin/env bash\n", 0o755)}
    if not opt.get("no-dockerfile"):
        files["Dockerfile"] = (df, 0o644)
    if opt.get("big-server"):
        files["pad"] = (os.urandom(2 << 20), 0o644)
    targz(os.path.join(out, top + ".tar.gz"), top, files, opt.get("server-hostile"))
    names.append(top + ".tar.gz")
if opt.get("with-image"):
    for arch in ("amd64", "arm64"):
        n = "lanternfish-daemon-%s-%s.tar.gz" % (ver, arch)
        with open(os.path.join(out, n), "wb") as f:
            f.write(("image %s %s\n" % (ver, arch)).encode())
        names.append(n)

with open(os.path.join(out, "MANIFEST"), "w") as m:
    m.write("lanternfish-release %s\n" % opt.get("manifest-version", ver))
    for n in sorted(names):
        with open(os.path.join(out, n), "rb") as f:
            m.write("%s  %s\n" % (hashlib.sha256(f.read()).hexdigest(), n))
EOF
sign() { # DIR KEY
  rm -f "$1/MANIFEST.sig"
  /usr/bin/ssh-keygen -Y sign -q -f "$K/$2" -n lanternfish-release "$1/MANIFEST" >/dev/null 2>&1 </dev/null
}
mkrel() { # SCENARIO VERSION KEY [OPTION VALUE]...
  local s="$1" ver="$2" key="$3"
  shift 3
  python3 -I "$TMP/mkrel.py" "$TMP/www/$s" "$ver" base "$BASEREF" "$@"
  sign "$TMP/www/$s" "$key"
}
mkrel good "$V" primary
mkrel v3 "$V3" primary
mkrel backup "$V" backup
mkrel wrongkey "$V" wrong
mkrel nosig "$V" primary; rm -f "$TMP/www/nosig/MANIFEST.sig"
mkrel emptysig "$V" primary; : >"$TMP/www/emptysig/MANIFEST.sig"
mkrel badmanifest "$V" primary; printf 'lanternfish-release %s\n' "$V" >>"$TMP/www/badmanifest/MANIFEST"
mkrel wrongver "$V" primary manifest-version 0.1.9
mkrel badclient "$V" primary
mkrel badqs "$V" primary
mkrel badserver "$V" primary
for s in badclient badqs badserver; do
  case "$s" in
    badclient) for f in "$TMP/www/$s"/lanternfish-client-*; do printf 'x' >>"$f"; done ;;
    badqs) printf 'x' >>"$TMP/www/$s/lanternfish-quickstart-$V.tar.gz" ;;
    badserver) for f in "$TMP/www/$s"/lanternfish-"$V"-*-linux-gnu.tar.gz; do printf 'x' >>"$f"; done ;;
  esac
done
HOSTILE="symlink dotdot abs second hardlink device"
for k in $HOSTILE; do
  mkrel "hc-$k" "$V" primary client-hostile "$k"
  mkrel "hq-$k" "$V" primary qs-hostile "$k"
  mkrel "hs-$k" "$V" primary server-hostile "$k"
done
mkrel unstamped "$V" primary qs-stamp 0.1.9
mkrel noserver "$V" primary no-server arm64
mkrel nodockerfile "$V" primary no-dockerfile 1
mkrel dfversion "$V" primary df-version 0.1.9
mkrel dfbase "$V" primary df-base "debian:trixie-slim@sha256:0000000000000000000000000000000000000000000000000000000000000000"
mkrel dffrom2 "$V" primary df-extra 'FROM ${RUNTIME}|RUN true'
mkrel dffromother "$V" primary df-from 'FROM debian:trixie-slim'
mkrel dffromstage "$V" primary df-from 'FROM ${RUNTIME} AS base'
mkrel dffrom3 "$V" primary df-extra 'FROM busybox'
mkrel dffromlower "$V" primary df-extra '  from busybox'
mkrel dfargdup "$V" primary df-from $'arg RUNTIME=busybox\nFROM ${RUNTIME}'
mkrel dfcommit39 "$V" primary df-commit 0123456789abcdef0123456789abcdef0123456
mkrel dfcommit41 "$V" primary df-commit 0123456789abcdef0123456789abcdef012345678
mkrel dfcommitupper "$V" primary df-commit 0123456789ABCDEF0123456789abcdef01234567
mkrel dfnoepoch "$V" primary df-epoch none
mkrel dfepochbad "$V" primary df-epoch 17650000x0
mkrel withimage "$V" primary with-image 1
mkrel slow "$V" primary big-server 1
touch "$TMP/www/slow/lanternfish-$V-aarch64-unknown-linux-gnu.tar.gz.slow"

# --- the HTTPS server ----------------------------------------------------------
cat >"$TMP/srv.py" <<'EOF'
import http.server, os, socketserver, ssl, sys, time
root, cert, key, log, limit = sys.argv[1:6]
# As in ops/release/homebrew-check.sh: the loop that accepts connections waits
# for no client. The handshake is made in the connection's own thread, and a
# client that keeps the server waiting for LIMIT seconds is dropped.
class H(http.server.SimpleHTTPRequestHandler):
    timeout = float(limit)
    def __init__(self, *a, **k):
        super().__init__(*a, directory=root, **k)
    def setup(self):
        self.request.settimeout(self.timeout)
        self.request.do_handshake()
        super().setup()
    def log_message(self, fmt, *args):
        pass
    def do_GET(self):
        with open(log, "a") as f:
            f.write("GET %s\n" % self.path)
        p = os.path.join(root, self.path.lstrip("/"))
        if os.path.exists(p + ".slow"):
            data = open(p, "rb").read()
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            for i in range(0, len(data), 131072):
                self.wfile.write(data[i:i + 131072]); self.wfile.flush(); time.sleep(0.5)
            return
        return super().do_GET()
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(cert, key)
# http.server looks up the name of its address, which can take longer than the
# wait for the port. No name is used here.
class Server(http.server.ThreadingHTTPServer):
    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]
s = Server(("127.0.0.1", 0), H)
s.socket = ctx.wrap_socket(s.socket, server_side=True, do_handshake_on_connect=False)
print(s.server_address[1], flush=True)
s.serve_forever()
EOF
SRVLOG="$TMP/srv.log"
: >"$SRVLOG"
python3 -I "$TMP/srv.py" "$TMP/www" "$TMP/ca/cert.pem" "$TMP/ca/key.pem" "$SRVLOG" 30 >"$TMP/srv.port" 2>"$TMP/srv.err" &
SRV=$!
for _ in $(seq 1 100); do
  [ ! -s "$TMP/srv.port" ] && kill -0 "$SRV" 2>/dev/null || break # it has ended: nothing to wait for
  sleep 0.1
done
PORT="$(cat "$TMP/srv.port")"
[ -n "$PORT" ] || { echo "install-test.sh: the HTTPS server did not start" >&2; cat "$TMP/srv.err" >&2; exit 1; }
BASE="https://127.0.0.1:$PORT"
gets() { grep -c "^GET /$1/" "$SRVLOG" || true; }

# --- the fake docker ----------------------------------------------------------
# The FD_* settings come from the environment or, when the installer runs
# docker with a cleared one, from $HOME/.fd-env (written by newhome and
# inst). FD_VERSION (engine version), FD_OS (OperatingSystem), FD_ARCH
# (Architecture), FD_UNREACHABLE=1, FD_NOCOMPOSE=1, FD_ROOT (DockerRootDir),
# FD_NOBUILDX=1 (no buildx plugin), FD_CONTEXT (docker context show),
# FD_NOBUILDER=1 (buildx inspect fails), FD_DRIVER (its driver), FD_LOADED
# (image names already in the engine, space separated, made on the first
# call, with the facts FD_LOADED_FACTS). The engine's images are files
# under FD_STATE: ids/<hex> holds an image's facts
# (os|arch|user|version|revision|created label|created|label keys), and
# tags/<name> its id. As the real engine does:
#   - image inspect answers "No such image: <name>" for a name or id it
#     does not hold, and fails the installer's earlier template
#     ({{.Config.User}} beside index .Config.Labels) on an image with no
#     User;
#   - image rm of an id with one tag removes the tag and the image, and
#     refuses an id with more than one;
#   - buildx build takes SOURCE_DATE_EPOCH from the environment as the
#     created label and date, and BUILDX_GIT_LABELS=full labels the image
#     with a git revision and source.
# FD_INSPECT_FAIL makes image inspect fail with another error: all, facts
# (only the facts template), name-after-build (a name but the build's
# temporary one, once a build ran), tmp-after-build (that one, then),
# base (the Debian base image's reference, never an id);
# FD_INSPECT_ODD=base has image inspect of that reference succeed and
# print nothing;
# FD_LS_FAIL=1 makes image ls fail. A build records its environment, PATH
# and context (modes and names) in FD_STATE/build, and FD_BUILD_FAIL makes
# it fail as a real one does (ratelimit, hub, debian, disk, git, other,
# escape) or succeed without loading the image (noload); FD_BAD_FACTS
# gives the image another platform (arch), created label (created),
# created date (date), an extra label (labels) or no user (user);
# FD_CREATED gives the image that created date, as an engine outside UTC
# prints it (2026-12-17T11:20:08.014631093-07:00: buildx on any store,
# the classic builder on the containerd store);
# FD_BUILD_SLEEP waits first; FD_TAG_DURING_BUILD=1 has another image take
# the name meanwhile; FD_NAME_BUILT=1 has something name the image built
# (someone/else:1). As the classic builder does, docker build (not buildx)
# keeps the base it pulled (tagged with its reference) and an untagged
# image per step it finished, each shown as " ---> <short id>", for every
# failure but hub and ratelimit; buildx keeps neither as an image.
# FD_BASE_DIGEST=1 has the classic build pull the base by its digest
# without a tag, as a graphdriver engine does: its reference finds it, and
# nothing names it ({{len .RepoTags}} is 0). FD_NAME_STEP=1 has something
# name the classic build's second step image (someone/step:1). As
# buildx does, buildx inspect and build write their state under
# BUILDX_CONFIG, or ~/.docker/buildx without it. FD_TAG_STEAL=1 has another
# image take the name as docker tag runs; FD_TAG_SLEEP=before:N or after:N
# has docker tag wait before or after it names the image; FD_RM_FAIL=1
# makes image rm fail. As the engine does, each classic step image has the
# step before as its parent (the classic build's image has the last step),
# and image rm also removes the untagged parents that no other image
# builds on, unless --no-prune. image rm of a name the image shares with
# others removes only that name. A build's --tag names the image it made.
# FD_STORE=containerd is the containerd image store: the engine's id of a
# built image is its manifest digest, while buildx's --iidfile holds its
# config digest (buildx always writes the config digest there); buildx's
# --metadata-file holds both (containerimage.digest and
# containerimage.config.digest), whatever the store. FD_IID_ODD=1 has the
# build report, in --iidfile and the metadata, an id the engine does not
# give the image. pull makes the Debian base image as the classic build
# does, and fails as a registry does (FD_BUILD_FAIL ratelimit or hub);
# run of an image the engine holds lists its --mount's src as ls -A1 does,
# but FD_SHARE=denied (Docker Desktop's "mounts denied"), empty (Colima:
# the virtual machine's own, empty folder), other (as many entries, other
# names) or fail (another error). --mount is read as docker reads it, as
# one CSV record: a double quote inside a quoted field must be doubled,
# and one in a field not quoted is refused. FD_RUN_SLEEP waits first
# (FD_STATE/running marks it); FD_PULL_SLEEP has pull wait first
# (FD_STATE/pulling, its process id), and FD_PULL_IGNORE=1 has it ignore
# INT, TERM and HUP. FD_RM_HANG has rm (a container's removal) wait that
# many seconds first, as a hung engine. FD_META_ODD=1 has buildx's metadata give another
# config digest than its --iidfile. FD_DROP_NAME=1 has something remove
# the release's name just before the installer asks how many names the
# image under the temporary name has. buildx build runs as docker runs
# its plugins: docker starts the build as a child process and waits for
# it. A TERM to docker does not reach that child (as when docker cannot
# make its socket in TMPDIR): docker goes on waiting, and the child builds
# and loads; a TERM to the child stops it. FD_PLUGIN=orphan: docker dies
# of a TERM, and the child ignores it, builds and loads after docker died
# (FD_STATE/plugin holds the child's process id, FD_STATE/cli docker's).
# FD_PLUGIN=detached: the same child, but docker is not its parent, and
# lives until a TERM (FD_STATE/building: the build has printed its first
# lines, and does not die of a closed pipe when their reader ends): what
# the installer finds when docker is ending just as it looks (docker still
# answers, its child has another parent already). FD_OTHER=1 gives that
# docker another child, which a TERM ends. FD_PLUGIN=lost: the same child
# again, but docker takes a second to die of the TERM, and ps does not show
# the build as its child: what the installer sees when docker dies just as it
# looks. FD_BUILD_WAIT=1 has the build make FD_STATE/waiting, its output
# written, and wait until FD_STATE/go is there (2 minutes at most).
# FD_STEPS_FIRST=1 has the
# classic build make its steps first, then wait FD_BUILD_SLEEP.
# FD_HOLD=PLACE: the first call that comes to PLACE makes FD_STATE/held and
# waits there for FD_STATE/release. The places: ask (the image under the
# build's temporary name is asked for, with its number of names), inspect
# (buildx inspect), rm and
# rm-done (before and after an image is removed by that name).
# FD_LATE=FILE: once FD_STATE/sent is there, an image inspect removes FILE
# and gives what waits for that (see the "late" script) 3 s to run.
# Every call is logged to FD_LOG.
cat >"$TMP/fakebin/docker" <<'EOF'
#!/bin/sh
if [ -z "${FD_STATE:-}" ] && [ -f "${HOME:-/nonexistent}/.fd-env" ]; then . "$HOME/.fd-env"; fi
[ -n "${FD_IN_PLUGIN:-}" ] || printf '%s\n' "$*" >>"${FD_LOG:-/dev/null}"
S=${FD_STATE:-/nonexistent-fd-state}
mkdir -p "$S/ids" "$S/tags" 2>/dev/null || true
LABELS=dev.lanternfish.quickstart-tls,org.opencontainers.image.created,org.opencontainers.image.description,org.opencontainers.image.licenses,org.opencontainers.image.revision,org.opencontainers.image.title,org.opencontainers.image.version
tagf() { printf '%s/tags/%s' "$S" "$(printf '%s' "$1" | tr '/:' '__')"; }
digf() { printf '%s/digests/%s' "$S" "$(printf '%s' "$1" | tr '/:@' '___')"; }
hexof() { printf '%s' "$1" | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-64; }
if [ -n "${FD_LOADED:-}" ] && [ ! -e "$S/loaded" ]; then
  : >"$S/loaded"
  for n in $FD_LOADED; do
    i=$(hexof "$n")
    echo "${FD_LOADED_FACTS:-linux|arm64|10001:10001|0.2.0|feedfacefeedfacefeedfacefeedfacefeedface|1765000000|2025-12-06T05:46:40.123456789Z|$LABELS}" >"$S/ids/$i"
    echo "sha256:$i" >"$(tagf "$n")"
  done
fi
# idof NAME-OR-ID: the image's hex id, or false
idof() {
  case "$1" in
    sha256:*) i=${1#sha256:} ;;
    *)
      if [ -f "$(tagf "$1")" ]; then i=$(cat "$(tagf "$1")"); elif [ -f "$(digf "$1")" ]; then i=$(cat "$(digf "$1")"); else return 1; fi
      i=${i#sha256:} ;;
  esac
  [ -f "$S/ids/$i" ] || return 1
  echo "$i"
}
fld() { cut -d'|' -f"$2" "$S/ids/$1"; }
q() { [ -z "$1" ] || printf '"%s"' "$1"; }
ntags() { n=0; for t in "$S"/tags/*; do [ -f "$t" ] && [ "$(cat "$t")" = "$1" ] && n=$((n + 1)); done; echo "$n"; }
hold() {
  [ "${FD_HOLD:-}" = "$1" ] && [ ! -e "$S/held" ] || return 0
  : >"$S/held"; w=0
  while [ ! -e "$S/release" ] && [ "$w" -lt 300 ]; do sleep 0.1; w=$((w + 1)); done
}
nosuch() { echo "Error response from daemon: No such image: $1" >&2; exit 1; }
denied() { echo "permission denied while trying to connect to the docker API at unix:///var/run/docker.sock" >&2; exit 1; }
case "$*" in
  "version --format {{.Server.Version}}")
    [ "${FD_UNREACHABLE:-0}" = 1 ] && { echo "Cannot connect to the Docker daemon" >&2; exit 1; }
    echo "${FD_VERSION:-29.1.3}" ;;
  "info --format {{.OperatingSystem}}") echo "${FD_OS:-Debian GNU/Linux 13 (trixie)}" ;;
  "info --format {{.Architecture}}") echo "${FD_ARCH:-aarch64}" ;;
  "info --format {{.DockerRootDir}}") echo "${FD_ROOT:-/nonexistent-docker-root}" ;;
  "context inspect --format {{.Endpoints.docker.Host}}") echo "unix:///var/run/docker.sock" ;;
  "context show") echo "${FD_CONTEXT:-default}" ;;
  "compose version"*) [ "${FD_NOCOMPOSE:-0}" = 1 ] && { echo "docker: 'compose' is not a docker command." >&2; exit 1; }; echo "Docker Compose version v2.40.3" ;;
  "buildx version")
    [ "${FD_NOBUILDX:-0}" = 1 ] && { echo "docker: 'buildx' is not a docker command." >&2; exit 1; }
    echo "github.com/docker/buildx v0.31.1 0000000" ;;
  "buildx inspect "*)
    d=${BUILDX_CONFIG:-${HOME:-/nonexistent}/.docker/buildx}; mkdir -p "$d/instances" 2>/dev/null || true
    hold inspect
    [ "${FD_NOBUILDER:-0}" = 1 ] && { echo "ERROR: no builder \"$3\" found" >&2; exit 1; }
    printf 'Name:          %s\nDriver:        %s\n\nNodes:\nName:      %s\n' "$3" "${FD_DRIVER:-docker}" "$3" ;;
  "image ls --all --quiet --no-trunc")
    [ "${FD_LS_FAIL:-0}" = 1 ] && denied
    for f in "$S"/ids/*; do [ -f "$f" ] && echo "sha256:${f##*/}"; done; : ;;
  "image inspect "*)
    eval "last=\${$#}"
    fmt=''; [ "$3" != --format ] || fmt=$4
    if [ -n "${FD_LATE:-}" ] && [ -e "$S/sent" ] && [ -e "$FD_LATE" ]; then
      rm -f "$FD_LATE"; w=0
      while [ ! -e "$S/building" ] && [ ! -e "$S/pulling" ] && [ "$w" -lt 30 ]; do sleep 0.1; w=$((w + 1)); done
    fi
    case "$fmt:$last" in '{{.Id}} {{len .RepoTags}}:'*-try.*) hold ask ;; esac
    [ "${FD_INSPECT_FAIL:-}" != all ] || denied
    case "$last" in sha256:* | *-try.*) ;; *) [ "${FD_INSPECT_FAIL:-}" != name-after-build ] || [ ! -e "$S/built" ] || denied ;; esac
    case "$last" in *-try.*) [ "${FD_INSPECT_FAIL:-}" != tmp-after-build ] || [ ! -e "$S/built" ] || denied ;; esac
    case "$last" in debian:*@sha256:*) [ "${FD_INSPECT_FAIL:-}" != base ] || denied ;; esac
    case "$last" in debian:*@sha256:*) [ "${FD_INSPECT_ODD:-}" != base ] || exit 0 ;; esac
    i=$(idof "$last") || nosuch "$last"
    case "$fmt" in
      '{{.Id}}') echo "sha256:$i" ;;
      '{{len .RepoTags}}') ntags "sha256:$i" ;;
      '{{.Id}} {{len .RepoTags}}')
        case "$last" in *-try.*) [ "${FD_DROP_NAME:-0}" != 1 ] || rm -f "$(tagf "${last%-try.*}")" ;; esac
        echo "sha256:$i $(ntags "sha256:$i")" ;;
      *'{{.Config.User}}'*)
        [ "${FD_INSPECT_FAIL:-}" != facts ] || denied
        [ -n "$(fld "$i" 3)" ] || { echo "template parsing error: template: :1:43: executing \"\" at <.Config.User>: map has no entry for key \"User\"" >&2; exit 1; }
        echo "sha256:$i $(fld "$i" 1)/$(fld "$i" 2) $(fld "$i" 3) $(fld "$i" 4) $(fld "$i" 5)" ;;
      *'index . "Config"'*)
        [ "${FD_INSPECT_FAIL:-}" != facts ] || denied
        k=''; for x in $(fld "$i" 8 | tr ',' ' '); do k="$k\"$x\""; done
        printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$(q "$(fld "$i" 1)")" "$(q "$(fld "$i" 2)")" "$(q "$(fld "$i" 3)")" \
          "$(q "$(fld "$i" 4)")" "$(q "$(fld "$i" 5)")" "$(q "$(fld "$i" 6)")" "$(q "$(fld "$i" 7)")" "$k" ;;
      '') echo "[{}]" ;;
      *) echo "fake docker: a template it does not know: $fmt" >&2; exit 3 ;;
    esac ;;
  "tag "*)
    i=$(idof "$2") || nosuch "$2"
    case "${FD_TAG_SLEEP:-}" in before:*) sleep "${FD_TAG_SLEEP#*:}" ;; esac
    printf 'sha256:%s\n' "$i" >"$(tagf "$3")"
    if [ "${FD_TAG_STEAL:-0}" = 1 ]; then
      o=$(hexof stolen); echo "linux|arm64|10001:10001|0.2.0|stolen|1765000000|2025-12-06T05:46:40Z|$LABELS" >"$S/ids/$o"
      echo "sha256:$o" >"$(tagf "$3")"
    fi
    case "${FD_TAG_SLEEP:-}" in after:*) sleep "${FD_TAG_SLEEP#*:}" ;; esac ;;
  "image rm "*)
    eval "last=\${$#}"
    i=$(idof "$last") || nosuch "$last"
    case "$last" in *-try.*) hold rm ;; esac
    case "$last" in
      sha256:*) ;;
      *) if [ "$(ntags "sha256:$i")" -gt 1 ]; then rm -f "$(tagf "$last")"; echo "Untagged: $last"; exit 0; fi ;;
    esac
    [ "${FD_RM_FAIL:-0}" != 1 ] || { echo "Error response from daemon: conflict: unable to delete $i (cannot be forced) - image is being used by running container 0123abcd" >&2; exit 1; }
    [ "$(ntags "sha256:$i")" -le 1 ] || { echo "Error response from daemon: conflict: unable to delete $i (must be forced) - image is referenced in multiple repositories" >&2; exit 1; }
    for t in "$S"/tags/*; do [ -f "$t" ] && [ "$(cat "$t")" = "sha256:$i" ] && { echo "Untagged: ${t##*/}"; rm -f "$t"; }; done
    rm -f "$S/ids/$i"; echo "Deleted: sha256:$i"
    case "$last" in *-try.*) hold rm-done ;; esac
    if [ "$3" != --no-prune ]; then
      while [ -f "$S/parent/$i" ]; do
        pp=$(cat "$S/parent/$i"); rm -f "$S/parent/$i"
        [ -f "$S/ids/$pp" ] && [ "$(ntags "sha256:$pp")" = 0 ] || break
        for c in "$S"/parent/*; do [ -f "$c" ] && [ "$(cat "$c")" = "$pp" ] && break 2; done
        rm -f "$S/ids/$pp"; echo "Deleted: sha256:$pp"; i=$pp
      done
    fi ;;
  "pull "*)
    eval "last=\${$#}"
    case "${FD_BUILD_FAIL:-}" in
      ratelimit) echo "Error response from daemon: toomanyrequests: You have reached your unauthenticated pull rate limit. https://www.docker.com/increase-rate-limit" >&2; exit 1 ;;
      hub) echo "Error response from daemon: Get \"https://registry-1.docker.io/v2/\": dial tcp: lookup registry-1.docker.io on 192.0.2.1:53: no such host" >&2; exit 1 ;;
    esac
    [ "${FD_PULL_IGNORE:-0}" != 1 ] || trap '' TERM HUP INT
    [ -z "${FD_PULL_SLEEP:-}" ] || { echo "$$" >"$S/pulling"; sleep "$FD_PULL_SLEEP"; }
    if ! idof "$last" >/dev/null; then
      echo "linux|arm64||||||" >"$S/ids/$(hexof "$last")"
      if [ "${FD_BASE_DIGEST:-0}" = 1 ]; then
        mkdir -p "$S/digests"; echo "sha256:$(hexof "$last")" >"$(digf "$last")"
      else
        echo "sha256:$(hexof "$last")" >"$(tagf "$last")"
      fi
    fi
    echo "Status: Downloaded newer image for $last" ;;
  "run "*)
    src='' img=''
    shift
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --mount)
          src=$(printf '%s' "$2" | awk 'BEGIN { RS = "\001" } {
            s = $0; n = length(s); i = 1; out = ""
            while (1) {
              f = ""
              if (substr(s, i, 1) == "\"") {
                i++
                while (1) {
                  if (i > n) { print "extraneous or missing \" in quoted-field"; exit 1 }
                  c = substr(s, i, 1)
                  if (c == "\"") {
                    d = substr(s, i + 1, 1)
                    if (d == "\"") { f = f "\""; i += 2; continue }
                    if (d == "," || i + 1 > n) { i++; break }
                    print "extraneous or missing \" in quoted-field"; exit 1
                  }
                  f = f c; i++
                }
              } else {
                while (i <= n && substr(s, i, 1) != ",") {
                  c = substr(s, i, 1)
                  if (c == "\"") { print "bare \" in non-quoted-field"; exit 1 }
                  f = f c; i++
                }
              }
              if (f ~ /^src=/) out = substr(f, 5)
              if (i > n) break
              i++
            }
            printf "%s", out
          }') || { echo "invalid argument \"$2\" for \"--mount\" flag: parse error on line 1: $src" >&2; exit 125; }
          shift ;;
        --pull | --network | --platform | --name | --user | --entrypoint) shift ;;
        --*) ;;
        *) img=$1; break ;;
      esac
      shift
    done
    idof "$img" >/dev/null || { echo "docker: Error response from daemon: No such image: $img" >&2; exit 125; }
    : >"$S/ran"
    [ -z "${FD_RUN_SLEEP:-}" ] || { : >"$S/running"; sleep "$FD_RUN_SLEEP"; }
    case "${FD_SHARE:-}" in
      denied) echo "docker: Error response from daemon: mounts denied: " >&2
        echo "The path $src is not shared from the host and is not known to Docker." >&2; exit 125 ;;
      empty) exit 0 ;;
      fail) echo "docker: Error response from daemon: something else" >&2; exit 125 ;;
      other) ls -A1 "$src" | sed 's/^/other-/'; exit 0 ;;
    esac
    ls -A1 "$src" ;;
  "buildx build "* | "build "*)
    if [ "$1" = buildx ] && [ -z "${FD_IN_PLUGIN:-}" ]; then
      echo "$$" >"$S/cli"
      if [ "${FD_PLUGIN:-}" = lost ]; then
        trap 'sleep 1; exit 143' TERM
        (FD_IN_PLUGIN=1 "$0" "$@" &)
        while :; do sleep 1; done
      fi
      if [ "${FD_PLUGIN:-}" = detached ]; then
        (FD_IN_PLUGIN=1 "$0" "$@" &)
        [ "${FD_OTHER:-0}" != 1 ] || { trap 'kill "$o"; exit 143' TERM; sleep 60 & o=$!; wait "$o"; }
        # (waits with no child, and keeps its arguments, as docker does)
        mkfifo "$S/never"; read -r _ <"$S/never"
      fi
      [ "${FD_PLUGIN:-}" = orphan ] || trap ':' TERM HUP
      FD_IN_PLUGIN=1 "$0" "$@" &
      k=$!
      r=0
      while kill -0 "$k" 2>/dev/null; do wait "$k" && r=0 || r=$?; done
      exit "$r"
    fi
    if [ -n "${FD_IN_PLUGIN:-}" ]; then
      case "${FD_PLUGIN:-}" in
        orphan | detached | lost) trap '' TERM HUP INT; echo "$$" >"$S/plugin" ;;
      esac
    fi
    bx=0; [ "$1" != buildx ] || bx=1
    iid='' plat='' ctx='' btag='' meta=''
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --iidfile) iid=$2; shift ;;
        --tag) btag=$2; shift ;;
        --metadata-file) meta=$2; shift ;;
        --platform) plat=$2; shift ;;
        --builder | --file) shift ;;
        --*) ;;
        *) ctx=$1 ;;
      esac
      shift
    done
    d=${BUILDX_CONFIG:-${HOME:-/nonexistent}/.docker/buildx}
    [ "$bx" = 0 ] || { mkdir -p "$d/refs" 2>/dev/null && : >"$d/refs/fake" 2>/dev/null; } || true
    {
      echo "bxcfg ${BUILDX_CONFIG-unset}"
      echo "env DOCKER_DEFAULT_PLATFORM=${DOCKER_DEFAULT_PLATFORM-unset} BUILDX_BUILDER=${BUILDX_BUILDER-unset} DOCKER_BUILDKIT=${DOCKER_BUILDKIT-unset}"
      echo "path $PATH"
      echo "envnames $(env | sed -n 's/^\([A-Za-z_][A-Za-z0-9_]*\)=.*/\1/p' | grep -vxE 'PWD|OLDPWD|SHLVL|_|FD_IN_PLUGIN' | sort | tr '\n' ' ')"
      ls -ln "$ctx" | awk 'NR > 1 { print "ctx " substr($1, 1, 10) " " $NF }' | sort
    } >"$S/build"
    echo "#1 [internal] load build definition from Dockerfile"
    # as BuildKit does: the step echoed, with the refusal text in it
    echo "#6 [2/5] RUN apt-get update  && apt-get install -y git ca-certificates tini  && git --version | awk '{ print \"lanternfish: git is missing or older than 2.46, the minimum of lanternfish-daemon (MIN_GIT)\" }'"
    [ -z "${FD_BUILD_CR:-}" ] || printf 'step one\r\nprogress 10%%\rprogress 50%%\n\033[1mbold\n'
    : >"$S/building"
    [ -z "${FD_BUILD_SLEEP:-}" ] || [ "${FD_STEPS_FIRST:-0}" = 1 ] || sleep "$FD_BUILD_SLEEP"
    [ "${FD_BUILD_WAIT:-0}" != 1 ] || : >"$S/waiting"
    i=0
    while [ "${FD_BUILD_WAIT:-0}" = 1 ] && [ ! -e "$S/go" ] && [ "$i" -lt 1200 ]; do sleep 0.1; i=$((i + 1)); done
    if [ "${FD_TAG_DURING_BUILD:-0}" = 1 ]; then
      o=$(hexof other); echo "linux|arm64|10001:10001|0.2.0|other|1765000000|2025-12-06T05:46:40Z|$LABELS" >"$S/ids/$o"
      echo "sha256:$o" >"$(tagf "lanternfish/daemon:$(sed -n 's/^ARG LF_VERSION=//p' "$ctx/Dockerfile")")"
    fi
    if [ "$bx" = 0 ]; then
      case "${FD_BUILD_FAIL:-}" in
        hub | ratelimit) ;;
        *)
          b=$(sed -n 's/^ARG RUNTIME=//p' "$ctx/Dockerfile")
          if ! idof "$b" >/dev/null; then
            echo "linux|arm64||||||" >"$S/ids/$(hexof "$b")"
            if [ "${FD_BASE_DIGEST:-0}" = 1 ]; then
              mkdir -p "$S/digests"; echo "sha256:$(hexof "$b")" >"$(digf "$b")"
            else
              echo "sha256:$(hexof "$b")" >"$(tagf "$b")"
            fi
          fi
          echo " ---> $(hexof "$b" | cut -c1-12)"
          mkdir -p "$S/parent"; pa=$(hexof "$b")
          for st in 1 2; do
            si=$(hexof "step$st $(sed -n 's/^ARG LF_VERSION=//p' "$ctx/Dockerfile")")
            [ ! -f "$S/ids/$si" ] || echo " ---> Using cache"
            echo "linux|arm64||||||" >"$S/ids/$si"; echo "$pa" >"$S/parent/$si"; pa=$si
            [ "$st:${FD_NAME_STEP:-0}" != 2:1 ] || echo "sha256:$si" >"$(tagf someone/step:1)"
            echo " ---> $(printf '%s' "$si" | cut -c1-12)"
          done ;;
      esac
      [ "${FD_STEPS_FIRST:-0}" != 1 ] || sleep "$FD_BUILD_SLEEP"
    fi
    case "${FD_BUILD_FAIL:-}" in
      ratelimit) echo "#2 ERROR: failed to resolve source metadata for docker.io/library/debian@sha256:x: unexpected status from GET request to https://registry-1.docker.io/v2/library/debian/manifests/sha256:x: 429 Too Many Requests"
        echo "toomanyrequests: You have reached your unauthenticated pull rate limit."; exit 1 ;;
      hub) echo "ERROR: failed to solve: debian@sha256:x: failed to do request: Head \"https://registry-1.docker.io/v2/library/debian/manifests/sha256:x\": dial tcp: lookup registry-1.docker.io on 192.0.2.1:53: no such host"; exit 1 ;;
      debian) echo "#5 0.4 Err:1 http://deb.debian.org/debian trixie InRelease"
        echo "#5 0.4   Temporary failure resolving 'deb.debian.org'"
        echo "#5 0.5 W: Failed to fetch http://deb.debian.org/debian/dists/trixie/InRelease  Temporary failure resolving 'deb.debian.org'"
        echo "#5 0.6 E: Unable to locate package git"
        echo "Dockerfile:39"
        echo " 40 | >>>  && git --version | awk '{ print \"lanternfish: git is missing or older than 2.46, the minimum of lanternfish-daemon (MIN_GIT)\" }'"
        echo "ERROR: failed to solve: process \"/bin/sh -c apt-get update  && apt-get install -y git && git --version | awk 'lanternfish: git is missing or older than 2.46'\" did not complete successfully: exit code: 100"; exit 1 ;;
      disk) echo "ERROR: failed to solve: write /var/lib/docker/buildkit/x: no space left on device"; exit 1 ;;
      git) echo "#5 9.1 lanternfish: git is missing or older than 2.46, the minimum of lanternfish-daemon (MIN_GIT)"; exit 1 ;;
      other) echo "ERROR: something else"; exit 1 ;;
      escape) printf 'ERROR: \033]0;owned\007 \033[2J odd\n'; exit 1 ;;
    esac
    ver=$(sed -n 's/^ARG LF_VERSION=//p' "$ctx/Dockerfile")
    com=$(sed -n 's/^ARG LANTERNFISH_GIT_COMMIT=//p' "$ctx/Dockerfile")
    clabel=$(sed -n 's/^ARG SOURCE_DATE_EPOCH=//p' "$ctx/Dockerfile")
    p=$plat; [ "${FD_BAD_FACTS:-}" != arch ] || p=linux/s390x
    user=10001:10001; [ "${FD_BAD_FACTS:-}" != user ] || user=''
    rev=$com keys=$LABELS created="$(date -u +%Y-%m-%dT%H:%M:%S).123456789Z"
    if [ "$bx" = 1 ] && [ -n "${SOURCE_DATE_EPOCH:-}" ]; then
      clabel=$SOURCE_DATE_EPOCH
      created=$(date -u -d "@$SOURCE_DATE_EPOCH" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -r "$SOURCE_DATE_EPOCH" +%Y-%m-%dT%H:%M:%SZ)
    fi
    if [ "$bx" = 1 ] && [ "${BUILDX_GIT_LABELS:-}" = full ]; then
      rev=deadbeefdeadbeefdeadbeefdeadbeefdeadbeef
      keys=$(printf '%s\n' "$LABELS" com.docker.image.source.entrypoint org.opencontainers.image.source | tr ',' '\n' | sort | tr '\n' ',' | sed 's/,$//')
    fi
    [ "${FD_BAD_FACTS:-}" != created ] || clabel=1
    [ "${FD_BAD_FACTS:-}" != date ] || created=2001-01-01T00:00:00Z
    [ -z "${FD_CREATED:-}" ] || created=$FD_CREATED
    [ "${FD_BAD_FACTS:-}" != labels ] || keys="com.example.extra,$LABELS"
    [ "${FD_BAD_FACTS:-}" != rev ] || rev=fedcbafedcbafedcbafedcbafedcbafedcbafedc
    i=$(hexof "$ver $com $p")   # the config digest
    m=$(hexof "manifest $i")     # the manifest digest
    e=$i; [ "${FD_STORE:-}" != containerd ] || e=$m
    if [ "${FD_BUILD_FAIL:-}" != noload ]; then
      echo "${p%%/*}|${p#*/}|$user|$ver|$rev|$clabel|$created|$keys" >"$S/ids/$e"
      [ -z "$btag" ] || echo "sha256:$e" >"$(tagf "$btag")"
    fi
    [ "$bx" = 1 ] || [ -z "${pa:-}" ] || echo "$pa" >"$S/parent/$e"
    [ "${FD_NAME_BUILT:-0}" != 1 ] || echo "sha256:$e" >"$(tagf someone/else:1)"
    : >"$S/built"
    r=$i; [ "$bx" = 1 ] || r=$e
    [ "${FD_IID_ODD:-0}" != 1 ] || { r=$(hexof odd); i=$r; m=$r; }
    printf 'sha256:%s' "$r" >"$iid"
    [ "$bx" = 0 ] || [ -z "$meta" ] ||
      printf '{\n  "buildx.build.ref": "default/default/x",\n  "containerimage.config.digest": "sha256:%s",\n  "containerimage.descriptor": {\n    "digest": "sha256:%s",\n    "mediaType": "application/vnd.oci.image.manifest.v1+json",\n    "size": 1\n  },\n  "containerimage.digest": "sha256:%s"\n}' "$([ "${FD_META_ODD:-0}" != 1 ] && echo "$i" || hexof odd-config)" "$m" "$m" >"$meta"
    echo "#9 DONE 0.1s" ;;
  "rm "*) [ -z "${FD_RM_HANG:-}" ] || sleep "$FD_RM_HANG" ;;
  *) exit 0 ;;
esac
EOF
chmod 755 "$TMP/fakebin/docker"
TPATH="$TMP/fakebin:/usr/bin:/bin:/usr/sbin:/sbin"

# --- the scripts, filled per scenario -------------------------------------------
fill_out=""
fill() { # SCENARIO VERSION [more fill args]: writes $TMP/s/SCENARIO.sh
  local s="$1" ver="$2"
  shift 2
  fill_out="$(bash "$FILL" --version "$ver" --allowed-signers "$K/allowed_signers" \
    --base-url "$BASE/$s" --out "$TMP/s/$s.sh" "$@" 2>&1)" || {
    echo "install-test.sh: fill of $s failed:" >&2
    printf '%s\n' "$fill_out" >&2
    return 1
  }
}

REPOS="$TMP/repos"
mkdir -p "$REPOS/demo/.git"

# pty.py FILE CMD...: CMD in a terminal of its own, which is closed once
# FILE is there; its output until then, and its exit status
cat >"$TMP/pty.py" <<'EOF'
import os, pty, select, signal, sys
pid, fd = pty.fork()
if pid == 0:
    for s in ("SIGPIPE", "SIGXFSZ"):
        signal.signal(getattr(signal, s), signal.SIG_DFL)
    os.execvp(sys.argv[2], sys.argv[2:])
while not os.path.exists(sys.argv[1]):
    if select.select([fd], [], [], 0.05)[0]:
        try:
            os.write(1, os.read(fd, 65536))
        except OSError:
            break
os.close(fd)
st = os.waitpid(pid, 0)[1]
sys.exit(128 + os.WTERMSIG(st) if os.WIFSIGNALED(st) else os.WEXITSTATUS(st))
EOF

out="" rc=0 H=""
HN=0
XENV=()
# $H/.fd-env: the fake docker's settings, for a docker run with a cleared
# environment: FD_LOG, FD_STATE and the FD_* entries of XENV, plus "$@".
fdenv() {
  local kv
  {
    printf "FD_LOG='%s'\nFD_STATE='%s'\n" "$TMP/docker.log" "$TMP/engine/$HN"
    for kv in ${XENV[@]+"${XENV[@]}"} "$@"; do
      case "$kv" in FD_*=*) printf "%s='%s'\n" "${kv%%=*}" "${kv#*=}" ;; esac
    done
  } >"$H/.fd-env"
}
newhome() { HN=$((HN + 1)); H="$TMP/h/$HN"; mkdir -p "$H"; fdenv; }
# --try probes its port on 127.0.0.1 and refuses a busy one, so no run may
# depend on the real default (8765) being free: a run with --try and no
# --port gets --port $FREE, a port this test found free. The default itself
# is checked without binding it (the help text and the line that sets it).
withport() { # ARGS...: sets WARGS to ARGS, plus --port $FREE for --try without --port
  local a try=0 given=0
  for a in "$@"; do
    case "$a" in --try) try=1 ;; --port) given=1 ;; esac
  done
  WARGS=("$@")
  if [ "$try" = 1 ] && [ "$given" = 0 ]; then WARGS+=(--port "$FREE"); fi
}
inst() { # SCENARIO ARGS...: run the filled script of SCENARIO, as $SH, in $H
  local s="$1"
  shift
  withport "$@"
  fdenv
  out="$(cd "$TMP/cwd" && env -i HOME="$H" PATH="$IPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" ${XENV[@]+"${XENV[@]}"} \
    $SH "$TMP/s/$s.sh" ${WARGS[@]+"${WARGS[@]}"} 2>&1 </dev/null)" && rc=0 || rc=$?
}
pinst() { # the same, piped as from curl: cat script | sh -s -- ARGS
  local s="$1"
  shift
  withport "$@"
  fdenv
  out="$(cd "$TMP/cwd" && cat "$TMP/s/$s.sh" | env -i HOME="$H" PATH="$IPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" ${XENV[@]+"${XENV[@]}"} \
    $SH -s -- ${WARGS[@]+"${WARGS[@]}"} 2>&1)" && rc=0 || rc=$?
}
qsrun() { # ARGS...: run the installed lanternfish-quickstart in $H, from $TMP/cwd
  out="$(cd "$TMP/cwd" && env -i HOME="$H" PATH="$TPATH" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" ${XENV[@]+"${XENV[@]}"} \
    "$H/.local/bin/lanternfish-quickstart" "$@" 2>&1 </dev/null)" && rc=0 || rc=$?
}
# layer FUNCTION ARCHIVE TOP: one of the installer's own archive checks
# (lf_check_listing, lf_extract), read out of the filled script and run
# alone under $SH, so each layer is tested without the other.
layer() {
  local d="$TMP/layer/$HN"
  rm -rf "$d"; mkdir -p "$d"
  out="$(cd "$TMP/cwd" && env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C $SH -c '
    . "$1" || exit 9
    IFS="
"
    LF_VERSION=$2 lf_bins=lfrg lf_tmp=$3
    "$4" "$5" "$6" "$3/new" client
    echo "layer passed"' lf-layer "$TMP/s/lib.sh" "$V" "$d" "$1" "$2" "$3" 2>&1 </dev/null)" && rc=0 || rc=$?
}
# The names in DIR, read from inside it: a DIR called -t is then no option. One
# that cannot be read shows a name too, so it is never taken for an empty one.
# (Below, no `grep -q` after it: that ends early, and what still writes fails.)
names() { (CDPATH='' cd -- "$1" && ls -A) 2>/dev/null || echo "(cannot be read: $1)"; }
empty() { [ -z "$(names "$1")" ]; }
tidy() { ! names "$1" | grep -e '^lanternfish' -e '^(cannot be read' >/dev/null; } # nothing of the installer's in DIR
# The fake engine makes its directories when docker is first called: one that
# is not there holds nothing.
only() { [ ! -e "$1" ] || ! names "$1" | grep -vxF -e "$2" >/dev/null; } # DIR NAME: nothing in DIR but, at most, NAME
notry() { [ ! -e "$(E)/tags" ] || ! names "$(E)/tags" | grep -e '-try\.' -e '^(cannot be read' >/dev/null; } # no temporary name of a build
nothing() { # nothing under $H but what the test put there
  [ ! -e "$H/.local" ] && [ ! -e "$H/qs.log" ] && [ ! -e "$H/.docker" ]
}
SHARE=.local/share/lanternfish
SRV_ARM="lanternfish-$V-aarch64-unknown-linux-gnu.tar.gz"
SRV_AMD="lanternfish-$V-x86_64-unknown-linux-gnu.tar.gz"
getf() { grep -c "^GET /$1/$2\$" "$SRVLOG" || true; } # SCENARIO FILE: how often it was fetched
E() { printf '%s' "$TMP/engine/$HN"; }                # the fake engine of the current home
# mark NAME: make the file NAME in that engine (release lets a held docker go
# on). A broken installer may never have run docker, so that there is no
# engine: a failed check, and the suite goes on. (In a subshell: a failed
# redirection of ":" would end a POSIX shell.)
mark() { (: >"$(E)/$1") 2>/dev/null || truth "[$SH] there is a fake engine to mark $1 in (the installer ran docker)" 1; }
named() { [ -f "$(E)/tags/lanternfish_daemon_$V" ]; }  # lanternfish/daemon:$V is in it
builds() { grep -cE '^(buildx )?build ' "$TMP/docker.log" || true; }
# nothing in the engine but, at most, the Debian base image (--try pulls
# it, when the engine does not hold it, to check what the engine lists in DIR)
nobuilt() {
  only "$(E)/ids" "$(hx "$BASEREF")" && only "$(E)/tags" "$(printf '%s' "$BASEREF" | tr '/:' '__')"
}
TRYTAG='lanternfish/daemon:[0-9.]*-try\.[0-9a-f]\{16\}' # the build's temporary name
# no image rm but of the build's temporary name alone (without --no-prune:
# docker then removes only the name, the image having another)
rm_only_tmp() { ! grep "^image rm" "$TMP/docker.log" | grep -vx "image rm --no-prune $TRYTAG" >/dev/null; }
hx() { printf '%s' "$1" | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-64; } # the fake's ids
LABELS=dev.lanternfish.quickstart-tls,org.opencontainers.image.created,org.opencontainers.image.description,org.opencontainers.image.licenses,org.opencontainers.image.revision,org.opencontainers.image.title,org.opencontainers.image.version
CTX_WANT="ctx -rw-r--r-- Dockerfile
ctx -rw-r--r-- LICENSE
ctx -rw-r--r-- NOTICE
ctx -rw-r--r-- THIRD-PARTY-LICENSE-TEXTS.txt
ctx -rw-r--r-- THIRD-PARTY-LICENSES.md
ctx -rw-r--r-- gitconfig
ctx -rwxr-xr-x lanternfish
ctx -rwxr-xr-x lanternfish-daemon"
case "$(uname -s) $(uname -m)" in
  "Darwin arm64" | "Darwin x86_64") TGT=aarch64-apple-darwin ;;
  "Linux x86_64" | "Linux amd64") TGT=x86_64-unknown-linux-musl ;;
  "Linux aarch64" | "Linux arm64") TGT=aarch64-unknown-linux-musl ;;
  *) echo "install-test.sh: no client target for $(uname -s) $(uname -m)" >&2; exit 1 ;;
esac

# ===========================================================================
# The fill step (shell independent)
# ===========================================================================
SH=/bin/sh
fo="$TMP/fill"
mkdir -p "$fo"
frun() { out="$(bash "$FILL" "$@" 2>&1)" && rc=0 || rc=$?; }
frun --allowed-signers "$K/allowed_signers" --out "$fo/a.sh"
check "fill refuses: no --version" 2 "$rc" "$out" "version"
for bad in 0.2 0.2.0-dirty v0.2.0 0.2.0.1 '0.2.0 ' 1.2.x; do
  frun --version "$bad" --allowed-signers "$K/allowed_signers" --out "$fo/a.sh"
  check "fill refuses version '$bad'" 2 "$rc" "$out" "version"
done
grep '^#' "$ROOT/ops/release/allowed_signers" >"$fo/nokeys"
frun --version "$V" --allowed-signers "$fo/nokeys" --out "$fo/a.sh"
check "fill refuses: an allowed_signers with comments only" 1 "$rc" "$out" "no release key"
truth "fill refused: nothing written" "$([ ! -e "$fo/a.sh" ]; echo $?)"
# The committed keys, by default: the two fingerprints its own comments
# state, in order, and the fill names both.
frun --version "$V" --out "$fo/committed.sh"
cfps="$(awk '$1 == "#" && ($2 == "primary" || $2 == "backup") { print $3 }' "$ROOT/ops/release/allowed_signers")"
kfps="$(grep -v '^#' "$ROOT/ops/release/allowed_signers" | while read -r _ _ t b _; do
  printf '%s %s\n' "$t" "$b" >"$fo/one.pub"; /usr/bin/ssh-keygen -l -E sha256 -f "$fo/one.pub" | awk '{ print $2 }'; done)"
check "fill: the committed allowed_signers" 0 "$rc" "$out" "$(printf '%s\n' "$kfps" | head -1 | sed 's/[].[*^$]/\\&/g')"
truth "the committed allowed_signers holds two keys, with the fingerprints it states" \
  "$([ "$(printf '%s\n' "$kfps" | grep -c '^SHA256:')" = 2 ] && [ "$kfps" = "$cfps" ]; echo $?)"
mkas() { printf '%s\n' "$@" >"$fo/as"; }
P1="$(cut -d' ' -f1,2 "$K/primary.pub")" P2="$(cut -d' ' -f1,2 "$K/backup.pub")" P3="$(cut -d' ' -f1,2 "$K/wrong.pub")"
NSL='namespaces="lanternfish-release,lanternfish-installer"'
fas() { # name, pattern, allowed_signers lines...
  local n="$1" p="$2"
  shift 2
  mkas "$@"
  frun --version "$V" --allowed-signers "$fo/as" --out "$fo/a.sh"
  check "fill refuses: $n" 1 "$rc" "$out" "$p"
  truth "fill refused ($n): nothing written" "$([ ! -e "$fo/a.sh" ]; echo $?)"
}
fas "three keys" "at most two" "release@lanternfish.io $NSL $P1" "release@lanternfish.io $NSL $P2" "release@lanternfish.io $NSL $P3"
fas "the same key twice" "twice" "release@lanternfish.io $NSL $P1" "release@lanternfish.io $NSL $P1"
fas "another principal" "principal" "someone@example.org $NSL $P1"
fas "no lanternfish-release namespace" "namespace" "release@lanternfish.io namespaces=\"lanternfish-installer\" $P1"
fas "no namespaces option" "namespace" "release@lanternfish.io $P1"
fas "an RSA key" "key type" "release@lanternfish.io $NSL ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQC7"
fas "a key that is not base64" "key" "release@lanternfish.io $NSL ssh-ed25519 AAAA!!!notbase64"
fas "a key whose blob is another type" "key" "release@lanternfish.io $NSL ssh-ed25519 AAAAB3NzaC1yc2EAAAADAQABAAABAQC7"
fas "a short ed25519 key" "key" "release@lanternfish.io $NSL ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA=="
fas "a valid-before option" "option" "release@lanternfish.io $NSL,valid-before=\"20300101\" $P1"
mkas "release@lanternfish.io $NSL $P1"
frun --version "$V" --allowed-signers "$fo/as" --binaries "../x" --out "$fo/a.sh"
check "fill refuses a binary name with a path" 2 "$rc" "$out" "binary"
frun --version "$V" --allowed-signers "$fo/as" --binaries "" --out "$fo/a.sh"
check "fill refuses an empty binary list" 2 "$rc" "$out" "binary"
frun --version "$V" --allowed-signers "$fo/as" --base-url "http://127.0.0.1/x" --out "$fo/a.sh"
check "fill refuses an http:// base URL" 2 "$rc" "$out" "https"
frun --version "$V" --allowed-signers "$fo/as" --base-url "https://x/a'b" --out "$fo/a.sh"
check "fill refuses a base URL with a quote" 2 "$rc" "$out" "base URL"
frun --version "$V" --allowed-signers "$fo/as" --base-url "https://x/a/" --out "$fo/a.sh"
check "fill refuses a base URL ending in /" 2 "$rc" "$out" "base URL"
frun --version "$V" --allowed-signers "$fo/as" --nope --out "$fo/a.sh"
check "fill refuses an unknown argument" 2 "$rc" "$out" "unknown"
frun --version "$V" --allowed-signers "$fo/as" --out "$fo/one.sh"
check "fill: one key, the GitHub release URL by default" 0 "$rc" "$out" "SHA256:"
truth "fill: the default base URL is the GitHub release download URL of v$V" \
  "$(grep -qx "  LF_BASE_URL='https://github.com/stillglow-dev/lanternfish/releases/download/v$V'" "$fo/one.sh"; echo $?)"
truth "fill: the default client binary is lfrg" "$(grep -qx "  LF_BINARIES='lfrg'" "$fo/one.sh"; echo $?)"
frun --version "$V" --allowed-signers "$fo/as" --out "$fo/one.sh"
check "fill refuses to overwrite its output" 1 "$rc" "$out" "exists"
fill good "$V"
check "fill: primary and backup keys" 0 0 "$fill_out" "SHA256:"
truth "fill: no @@ left in the filled script" "$(! grep -q '@@' "$TMP/s/good.sh"; echo $?)"
truth "fill: the template holds placeholders" "$(grep -q '@@VERSION@@' "$TPL"; echo $?)"
truth "fill: only the five value lines differ from the template" \
  "$([ "$(awk 'NR == FNR { a[FNR] = $0; n = FNR; next } a[FNR] != $0 { c++ } END { print c + (n != FNR) }' "$TPL" "$TMP/s/good.sh")" = 5 ]; echo $?)"
fprs="$(for k in primary backup; do /usr/bin/ssh-keygen -l -E sha256 -f "$K/$k.pub" | awk '{print $2}'; done | paste -sd' ' -)"
truth "fill: the fingerprints are ssh-keygen's, in order ($fprs)" \
  "$(grep -qx "  LF_PUBKEY_FPRS='$fprs'" "$TMP/s/good.sh"; echo $?)"
sed '$d' "$TMP/s/good.sh" >"$TMP/s/lib.sh"
for s in /bin/sh /bin/dash /usr/bin/dash "/bin/bash --posix" "/bin/busybox sh"; do
  [ -x "${s%% *}" ] || continue
  truth "the filled script parses under $s -n" "$($s -n "$TMP/s/good.sh" >/dev/null 2>&1; echo $?)"
done

# The template itself refuses to run, even for --help and --dry-run.
for a in "" --help --dry-run "--try $REPOS"; do
  newhome
  out="$(env -i HOME="$H" PATH="$TPATH" /bin/sh "$TPL" $a 2>&1 </dev/null)" && rc=0 || rc=$?
  check "the unfilled template refuses to run ($a)" 1 "$rc" "$out" "placeholder"
  truth "the unfilled template wrote nothing ($a)" "$(nothing; echo $?)"
done

# A filled script edited by hand to a bad value still refuses.
hand() { # name, sed expression, pattern
  sed "$2" "$TMP/s/good.sh" >"$TMP/s/hand.sh"
  newhome; IPATH="$TPATH"; inst hand
  check "a hand-edited script refuses: $1" 1 "$rc" "$out" "$3"
  truth "a hand-edited script ($1) wrote nothing" "$(nothing; echo $?)"
}
hand "an http:// URL" "s|^  LF_BASE_URL='https://|  LF_BASE_URL='http://|" "not https"
# The key is new each run: its fingerprint's first character becomes
# another (x, or y when it is x already; the edit is never a no-op).
hand "a fingerprint that is not the key's" "s|^  LF_PUBKEY_FPRS='SHA256:x|  LF_PUBKEY_FPRS='SHA256:y|
t
s|^  LF_PUBKEY_FPRS='SHA256:.|  LF_PUBKEY_FPRS='SHA256:x|" "fingerprint"
hand "one fingerprint for two keys" "s|^  LF_PUBKEY_FPRS='\([^ ]*\) .*'|  LF_PUBKEY_FPRS='\1'|" "fingerprint"
hand "a bad version" "s|^  LF_VERSION='.*'|  LF_VERSION='0.2.0-x'|" "version"
hand "a placeholder put back" "s|^  LF_BINARIES='.*'|  LF_BINARIES='@@CLIENT_BINARIES@@'|" "placeholder"

for s in v3 backup wrongkey nosig emptysig badmanifest badclient badqs badserver unstamped noserver nodockerfile dfversion dfbase dffrom2 dffromother dffromstage dffrom3 dffromlower dfargdup dfcommit39 dfcommit41 dfcommitupper dfnoepoch dfepochbad withimage slow; do
  fill "$s" "$V"
done
rm -f "$TMP/s/v3.sh"; fill v3 "$V3"
fill wrongver "$V"
for k in $HOSTILE; do fill "hc-$k" "$V"; fill "hq-$k" "$V"; fill "hs-$k" "$V"; done
# a script that lists only the primary key
fill primaryonly "$V" --allowed-signers "$K/primary_only"
rm -rf "$TMP/www/primaryonly"; cp -R "$TMP/www/backup" "$TMP/www/primaryonly"

# What says that a directory holds nothing sees what one holds, whatever the
# directory is called, and never takes one that cannot be read for empty.
mkdir -p "$TMP/names/-t/lanternfish-install.x" "$TMP/names/-e" "$TMP/names/e/tags/x-try.1"
: >"$TMP/names/e/ids"
truth "a leftover in a directory called -t is seen" "$(cd "$TMP/names" && ! tidy -t && ! empty -t; echo $?)"
truth "... and an empty one called -e is empty" "$(cd "$TMP/names" && tidy -e && empty -e; echo $?)"
truth "... and one that is not there, or no directory, is not" \
  "$(cd "$TMP/names" && ! tidy gone && ! empty gone && ! empty e/ids && ! only e/ids x; echo $?)"
truth "... a build's temporary name is seen, and a list of names that cannot be read" \
  "$(E() { echo "$TMP/names/e"; }; ! notry && ! nobuilt && rm -r "$TMP/names/e/tags" && notry && : >"$TMP/names/e/tags" && ! notry; echo $?)"

# ===========================================================================
# The installer, under each shell
# ===========================================================================
suite_install() {
  local n f g s k l
  IPATH="$TPATH"
  XENV=()
  # --- the client alone ---------------------------------------------------
  newhome; inst good --dry-run
  check "[$SH] dry run: the plan, nothing written" 0 "$rc" "$out" "dry run: nothing downloaded"
  truth "[$SH] dry run wrote nothing" "$(nothing; echo $?)"
  newhome; inst good
  check "[$SH] client install" 0 "$rc" "$out" "linked .*$H/.local/bin/lfrg"
  check "[$SH] client install: the signature was checked" 0 "$rc" "$out" "ok: signature on MANIFEST"
  truth "[$SH] client install: lfrg runs from the link" \
    "$("$H/.local/bin/lfrg" x 2>/dev/null | grep -x "lfrg $V $TGT x" >/dev/null; echo $?)"
  truth "[$SH] client install: current is $V" "$([ "$(cat "$H/$SHARE/client/current")" = "$V" ]; echo $?)"
  truth "[$SH] client install: no quick start, no wrapper, no image" \
    "$([ ! -e "$H/$SHARE/quickstart" ] && [ ! -e "$H/.local/bin/lanternfish-quickstart" ] && [ ! -e "$H/$SHARE/images" ]; echo $?)"
  truth "[$SH] client install: the temporary directory is gone" "$(empty "$TMP/t"; echo $?)"
  inst good
  check "[$SH] client re-run: already installed" 0 "$rc" "$out" "already installed"
  inst good --uninstall --dry-run
  check "[$SH] uninstall dry run" 0 "$rc" "$out" "would remove $H/.local/bin/lfrg"
  truth "[$SH] uninstall dry run removed nothing" "$([ -L "$H/.local/bin/lfrg" ] && [ -d "$H/$SHARE/client/$V" ]; echo $?)"
  inst good --uninstall
  check "[$SH] client uninstall" 0 "$rc" "$out" "removed $H/$SHARE/client"
  truth "[$SH] client uninstall: link and files gone" "$([ ! -e "$H/.local/bin/lfrg" ] && [ ! -L "$H/.local/bin/lfrg" ] && [ ! -e "$H/$SHARE/client" ]; echo $?)"
  # stale leftovers of an interrupted run do not block
  # (no process has the id 999999999)
  newhome; mkdir -p "$H/$SHARE/client/.staging.old1/x" "$H/$SHARE/client/.staging.999999999.x" "$H/.local/bin/.lanternfish-install.999999999.x"
  inst good
  check "[$SH] leftovers of an interrupted run: install proceeds" 0 "$rc" "$out" "linked"
  truth "[$SH] leftovers: the old staging directory is removed" "$([ -z "$(ls -d "$H/$SHARE/client"/.staging.* "$H/.local/bin"/.lanternfish-install.* 2>/dev/null)" ]; echo $?)"
  mkdir -p "$H/.local/bin/.lanternfish-install.999999999.x"
  inst good --uninstall
  check "[$SH] leftovers: --uninstall removes the one beside the links too" 0 "$rc" "$(ls -A "$H/.local/bin")$out" "^lanternfish-install: removed $H/.local/bin/.lanternfish-install.999999999.x"
  truth "[$SH] ... and leaves nothing there" "$(empty "$H/.local/bin"; echo $?)"
  # paths with a newline, a leading '-' or a '*': none is split, read as an
  # option or expanded, and nothing but this run's own is removed
  mkdir -p "$TMP/nl/keep/d" "$TMP/nl/keep"$'\n'"y" "$TMP/cwd/-t"; : >"$TMP/nl/keep/f"
  for x in "$TMP/nl/keep"$'\n'"y" -t; do
    for a in "" "--try $REPOS"; do
      newhome; XENV=("TMPDIR=$x"); inst good $a; XENV=()
      check "[$SH] TMPDIR ${x##*/} ($a): installs" 0 "$rc" "$out" "^lanternfish-install: done"
      truth "[$SH] ... what the path's first line names is still there, and nothing of the installer's is" \
        "$([ -f "$TMP/nl/keep/f" ] && [ -d "$TMP/nl/keep/d" ] && (cd "$TMP/cwd" && tidy "$x"); echo $?)"
      mkdir -p "$TMP/nl/keep/d"; : >"$TMP/nl/keep/f"
    done
  done
  mkdir -p "$TMP/nl/r/.git" "$TMP/nl/r"$'\n'"/.git"; ln -sfn "$TMP/nl/r"$'\n' "$TMP/nl/link"
  newhome; inst good --try "$TMP/nl/link"
  check "[$SH] --try DIR, a link to a directory whose name ends in a newline: refused, not cut short" 1 "$rc" "$out" "holds a control character"
  truth "[$SH] ... nothing written" "$(nothing; echo $?)"
  newhome; inst good
  mkdir -p "$H/$SHARE/quickstart"; XENV=("XDG_STATE_HOME=$H/a"$'\n'"b"); inst good --uninstall; XENV=()
  check "[$SH] --uninstall, a newline in XDG_STATE_HOME: refused" 1 "$rc" "$out" "the path holds a newline. Nothing was changed"
  truth "[$SH] ... nothing removed" "$([ -L "$H/.local/bin/lfrg" ] && [ -d "$H/$SHARE/client/$V" ]; echo $?)"
  mkdir -p "$H/.local/state/lanternfish-quickstart/*"; : >"$H/.local/state/lanternfish-quickstart/*/args"
  inst good --uninstall
  check "[$SH] --uninstall, a quick start named '*' is set up: named as it is" 1 "$rc" "$out" "the quick start ? is still set up. Remove it first: LF_PROJECT=? lanternfish"

  # --- --try ----------------------------------------------------------------
  newhome; : >"$TMP/docker.log"; g="$(getf good "$SRV_ARM")"; ga="$(getf good "$SRV_AMD")"
  inst good --try "$REPOS"
  check "[$SH] --try: builds the image, installs and starts the quick start" 0 "$rc" "$out" "lanternfish-quickstart up --repos $REPOS"
  check "[$SH] --try: says it builds a Docker image" 0 "$rc" "$out" "builds a Docker image"
  check "[$SH] --try: names the base image by its digest" 0 "$rc" "$out" "builds a Docker image.*$BASEREF"
  check "[$SH] --try: names the hosts the engine contacts" 0 "$rc" "$out" "registry-1.docker.io.*deb.debian.org"
  check "[$SH] --try: says Debian's package versions can differ" 0 "$rc" "$out" "can differ"
  l="$(printf '%s\n' "$out" | grep -n 'builds a Docker image' | head -1 | cut -d: -f1 || true)"
  f="$(printf '%s\n' "$out" | grep -n "download .*MANIFEST" | head -1 | cut -d: -f1 || true)"
  truth "[$SH] --try: says so before any download (lines $l < $f)" "$([ -n "$l" ] && [ -n "$f" ] && [ "$l" -lt "$f" ]; echo $?)"
  truth "[$SH] --try: the server archive of the engine's arch (arm64) is fetched once, not amd64's" \
    "$([ "$(getf good "$SRV_ARM")" = $((g + 1)) ] && [ "$(getf good "$SRV_AMD")" = "$ga" ]; echo $?)"
  truth "[$SH] --try: one build, by the engine's own builder, for linux/arm64, loaded" \
    "$([ "$(builds)" = 1 ] && grep -qx "buildx build --builder default --platform linux/arm64 --load --provenance=false --sbom=false --progress=plain --tag $TRYTAG --iidfile /.*/iid --metadata-file /.*/metadata.json --file /.*/context/Dockerfile /.*/context" "$TMP/docker.log"; echo $?)"
  truth "[$SH] --try: the build's context is exactly the eight verified files, 0755 and 0644" \
    "$([ "$(grep '^ctx ' "$(E)/build")" = "$CTX_WANT" ]; echo $?)"
  truth "[$SH] --try: the image built was named lanternfish/daemon:$V (docker tag of its id)" \
    "$(named && grep -qx "tag sha256:[0-9a-f]\{64\} lanternfish/daemon:$V" "$TMP/docker.log"; echo $?)"
  truth "[$SH] --try: client installed" "$([ -L "$H/.local/bin/lfrg" ]; echo $?)"
  truth "[$SH] --try: quick start in $SHARE/quickstart/$V" "$([ -x "$H/$SHARE/quickstart/$V/quickstart.sh" ] && [ -f "$H/$SHARE/quickstart/$V/compose.yaml" ]; echo $?)"
  truth "[$SH] --try: no image archive and no images directory" "$([ ! -e "$H/$SHARE/images" ]; echo $?)"
  truth "[$SH] --try: the wrapper is a script, not a link, and execs the installed quickstart.sh" \
    "$([ -f "$H/.local/bin/lanternfish-quickstart" ] && [ ! -L "$H/.local/bin/lanternfish-quickstart" ] && [ -x "$H/.local/bin/lanternfish-quickstart" ] && grep -q "exec '$H/$SHARE/quickstart/$V/quickstart.sh' \"\$@\"" "$H/.local/bin/lanternfish-quickstart"; echo $?)"
  truth "[$SH] --try: the wrapper sets no LF_IMAGE_DIR" "$(! grep -q LF_IMAGE_DIR "$H/.local/bin/lanternfish-quickstart"; echo $?)"
  truth "[$SH] --try: quickstart.sh ran up --repos DIR" "$(grep -qx "run up --repos $REPOS --port $FREE" "$H/qs.log"; echo $?)"
  truth "[$SH] --try: quickstart.sh read nothing from stdin" "$(grep -qx "stdin 0" "$H/qs.log"; echo $?)"
  truth "[$SH] --try: quickstart.sh got LF_LFRG, the client this run installed" "$(grep -qx "lfrg $H/.local/bin/lfrg" "$H/qs.log"; echo $?)"
  check "[$SH] --try: the quick start's agent line names <bin dir>/lfrg" 0 "$rc" "$out" "claude mcp add lanternfish -- $H/.local/bin/lfrg mcp"
  check "[$SH] --try: the plan names the https address" 0 "$rc" "$out" "serves https://127.0.0.1:$FREE/"
  # the default port, without binding it: what --port N's help says, and the
  # line that falls back to it (a run that used it would need 8765 free)
  truth "[$SH] --try: without --port the port is 8765 (help text and the fallback line)" \
    "$(grep -q -- '--port N .*(default 8765)' "$TMP/s/good.sh" && grep -qF 'lf_try_port=${lf_port:-8765}' "$TMP/s/good.sh"; echo $?)"
  truth "[$SH] --try: the installer's own lines name no http address, token header or http transport" \
    "$(! printf '%s\n' "$out" | grep -v '^  claude mcp add' | grep -E 'http://127|Bearer|--transport http' >/dev/null; echo $?)"
  truth "[$SH] --try: quickstart.sh got LF_IMAGE and LF_IMAGE_DIR unset" \
    "$(grep -qx "lf_image unset" "$H/qs.log" && grep -qx "lf_image_dir unset" "$H/qs.log"; echo $?)"
  truth "[$SH] --try: quickstart.sh's docker is the caller's (through a private link)" \
    "$(grep -q "^docker /.*/docker\$" "$H/qs.log" && ! grep -q "^path .*$TMP/fakebin.*:/usr/bin" "$H/qs.log"; echo $?)"
  truth "[$SH] --try: quickstart.sh's PATH is the private link, the system directories, then docker's own directory" \
    "$(grep -qx "path /.*/docker-bin:/usr/bin:/bin:/usr/sbin:/sbin:$TMP/fakebin" "$H/qs.log"; echo $?)"
  truth "[$SH] --try: the build's PATH is the same (docker's credential helpers beside it)" \
    "$(grep -qx "path /.*/docker-bin:/usr/bin:/bin:/usr/sbin:/sbin:$TMP/fakebin" "$(E)/build"; echo $?)"
  truth "[$SH] --try: the temporary directory is gone" "$(empty "$TMP/t"; echo $?)"
  truth "[$SH] --try: the engine was asked its version, compose, architecture and builder" \
    "$(grep -q '^version --format' "$TMP/docker.log" && grep -q '^compose version' "$TMP/docker.log" && grep -q '^info --format {{.Architecture}}' "$TMP/docker.log" && grep -qx 'buildx inspect default' "$TMP/docker.log"; echo $?)"
  truth "[$SH] --try: docker builds, inspects and tags; besides, it only pulls the base, runs the one check of DIR, and removes the build's temporary name" \
    "$(! grep -vE '^(version|info|context (inspect|show)|compose version|image (inspect|ls)|buildx (version|inspect|build)|tag)( |$)' "$TMP/docker.log" | grep -vx "image rm --no-prune $TRYTAG" | grep -vx "pull --platform linux/arm64 $BASEREF" | grep -v '^run --rm --pull never --network none --platform linux/arm64 --name lf-try-check-' | grep . >/dev/null && grep -qx "image rm --no-prune $TRYTAG" "$TMP/docker.log" && [ "$(grep -c '^run ' "$TMP/docker.log")" = 1 ] && ! grep -q '^load' "$TMP/docker.log"; echo $?)"
  g="$(gets good)"; : >"$TMP/docker.log"
  inst good --try "$REPOS"
  check "[$SH] --try re-run: safe" 0 "$rc" "$out" "already installed"
  check "[$SH] --try re-run: the image is there, used, not built again" 0 "$rc" "$out" "already in this Docker engine.*not built again"
  check "[$SH] --try re-run: and its facts are shown" 0 "$rc" "$out" "platform linux/arm64, user 10001:10001, version $V, commit $C"
  check "[$SH] --try re-run: and compared with this release's" 0 "$rc" "$out" "platform, user and version are this release's"
  check "[$SH] --try re-run: the plan does not say it builds" 0 "$rc" "$out" "image:  *lanternfish/daemon:$V, already in this Docker engine"
  truth "[$SH] --try re-run: only MANIFEST and MANIFEST.sig fetched again" "$([ "$(gets good)" = $((g + 2)) ]; echo $?)"
  truth "[$SH] --try re-run: no build, no tag" "$([ "$(builds)" = 0 ] && ! grep -q '^tag ' "$TMP/docker.log"; echo $?)"
  truth "[$SH] --try re-run: up again" "$([ "$(grep -c '^run up' "$H/qs.log")" = 2 ]; echo $?)"
  inst good --uninstall
  check "[$SH] uninstall refuses while a quick start is set up" 1 "$rc" "$out" "lanternfish-quickstart destroy"
  truth "[$SH] refused uninstall removed nothing" \
    "$([ -L "$H/.local/bin/lfrg" ] && [ -f "$H/.local/bin/lanternfish-quickstart" ] && [ -d "$H/$SHARE/quickstart/$V" ]; echo $?)"
  qsrun destroy --yes
  check "[$SH] the wrapper runs the installed quick start (destroy)" 0 "$rc" "$out" "fake quickstart: destroyed"
  inst good --uninstall --dry-run
  check "[$SH] uninstall dry run covers the trial files" 0 "$rc" "$out" "would remove $H/.local/bin/lanternfish-quickstart"
  truth "[$SH] uninstall dry run removed nothing (trial)" "$([ -f "$H/.local/bin/lanternfish-quickstart" ]; echo $?)"
  : >"$TMP/docker.log"
  inst good --uninstall
  check "[$SH] uninstall after destroy: the image stays, and how to remove it" 0 "$rc" "$out" "lanternfish/daemon:$V stays in Docker.*docker image rm lanternfish/daemon:$V"
  check "[$SH] uninstall: says the base image and the build cache may stay too, and how to remove each" 0 "$rc" "$out" "Debian base image.*build cache.*docker image rm $BASEREF.*docker builder prune, which empties the build cache of every project on this Docker engine, not only lanternfish's"
  check "[$SH] uninstall: says BuildKit's token seed in ~/.docker stays" 0 "$rc" "$out" \
    "BuildKit's registry token seed, .token_seed and .token_seed.lock in docker's configuration directory ($H/.docker); they are docker's own"
  truth "[$SH] uninstall: client, quick start and wrapper are gone, and nothing of the installer's is left" \
    "$([ ! -e "$H/.local/bin/lfrg" ] && [ ! -e "$H/.local/bin/lanternfish-quickstart" ] && [ ! -e "$H/$SHARE" ]; echo $?)"
  truth "[$SH] uninstall runs no docker command; the image is still there" "$([ ! -s "$TMP/docker.log" ] && named; echo $?)"

  # --- uninstall finds a quick start wherever its state is ---------------------
  set_up() { [ -f "$1/lanternfish-quickstart/args" ]; }
  kept() { [ -f "$H/.local/bin/lanternfish-quickstart" ] && [ -d "$H/$SHARE/quickstart/$V" ]; }
  # XDG_STATE_HOME at install time, not at uninstall time
  newhome; XENV=("XDG_STATE_HOME=$TMP/xs/$HN")
  inst good --try "$REPOS"
  check "[$SH] --try with XDG_STATE_HOME set" 0 "$rc" "$out" "up --repos"
  truth "[$SH] its state is under that XDG_STATE_HOME" "$(set_up "$TMP/xs/$HN/lanternfish-quickstart"; echo $?)"
  XENV=(); inst good --uninstall
  check "[$SH] uninstall without that XDG_STATE_HOME: refused, the quick start is set up" 1 "$rc" "$out" "still set up"
  truth "[$SH] that refused uninstall removed nothing" "$(kept; echo $?)"
  XENV=("XDG_STATE_HOME=$TMP/xs/$HN"); qsrun destroy --yes; XENV=()
  inst good --uninstall
  check "[$SH] destroyed (with its XDG_STATE_HOME): uninstall" 0 "$rc" "$out" "uninstall done"
  # LF_STATE_DIR given to the command later, relative to the working directory
  newhome; inst good --try "$REPOS"; qsrun destroy --yes
  XENV=("LF_STATE_DIR=rel-state-$HN"); qsrun up --repos "$REPOS"; XENV=()
  truth "[$SH] lanternfish-quickstart up with a relative LF_STATE_DIR" "$([ "$rc" = 0 ] && set_up "$TMP/cwd/rel-state-$HN"; echo $?)"
  inst good --uninstall
  check "[$SH] uninstall without that LF_STATE_DIR: refused" 1 "$rc" "$out" "still set up"
  truth "[$SH] that refused uninstall removed nothing (LF_STATE_DIR)" "$(kept; echo $?)"
  XENV=("LF_STATE_DIR=rel-state-$HN"); qsrun destroy --yes; XENV=()
  inst good --uninstall
  check "[$SH] destroyed (with its LF_STATE_DIR): uninstall" 0 "$rc" "$out" "uninstall done"
  rm -rf "$TMP/cwd/rel-state-$HN"
  # a state directory that cannot be read is not taken for an empty one
  newhome; XENV=("XDG_STATE_HOME=$TMP/xs/$HN"); inst good --try "$REPOS"; XENV=()
  chmod 000 "$TMP/xs/$HN/lanternfish-quickstart" || true
  inst good --uninstall
  check "[$SH] uninstall with an unreadable state directory: refused" 1 "$rc" "$out" "cannot check"
  truth "[$SH] that refused uninstall removed nothing (unreadable)" "$(kept; echo $?)"
  chmod 700 "$TMP/xs/$HN/lanternfish-quickstart" || true
  # the note names an unreadable directory: the refusal names the note to edit
  newhome; inst good --try "$REPOS"; qsrun destroy --yes
  mkdir -p "$TMP/xs/$HN/noted"; printf '%s\n' "$TMP/xs/$HN/noted" >>"$H/$SHARE/quickstart/.state-dirs"; chmod 000 "$TMP/xs/$HN/noted"
  inst good --uninstall
  check "[$SH] uninstall with an unreadable noted state directory: refused, naming the note and its line" 1 "$rc" "$out" \
    "cannot check $TMP/xs/$HN/noted .*noted it in $H/$SHARE/quickstart/.state-dirs: make it readable, or, if no quick start keeps its state there, remove that line from the note"
  truth "[$SH] that refused uninstall removed nothing (noted, unreadable)" "$(kept; echo $?)"
  chmod 700 "$TMP/xs/$HN/noted"
  # a noted path that is not a directory (a file, a broken link) holds no quick start
  rmdir "$TMP/xs/$HN/noted"; : >"$TMP/xs/$HN/noted"; ln -s "$TMP/xs/$HN/gone" "$TMP/xs/$HN/broken"
  printf '%s\n' "$TMP/xs/$HN/broken" >>"$H/$SHARE/quickstart/.state-dirs"
  inst good --uninstall
  check "[$SH] uninstall with noted paths that are a file and a broken link: done" 0 "$rc" "$out" "uninstall done"
  # a noted path that cannot be examined is not taken for one that is gone:
  # a link into a directory that cannot be searched, and a directory under one
  newhome; inst good --try "$REPOS"; qsrun destroy --yes; L="$TMP/xs/$HN"
  mkdir -p "$L/locked/real"; ln -s "$L/locked/real" "$L/viadlink"; chmod 000 "$L/locked"
  printf '%s\n' "$L/viadlink" >>"$H/$SHARE/quickstart/.state-dirs"
  inst good --uninstall; chmod 700 "$L/locked"
  check "[$SH] uninstall with a noted link into a directory that cannot be searched: refused, naming the link and the note" 1 "$rc" "$out" \
    "cannot check $L/viadlink .*noted it in $H/$SHARE/quickstart/.state-dirs"
  truth "[$SH] that refused uninstall removed nothing (noted link, unsearchable)" "$(kept; echo $?)"
  newhome; inst good --try "$REPOS"; qsrun destroy --yes; L="$TMP/xs/$HN"
  mkdir -p "$L/locked/real"; chmod 000 "$L/locked"
  printf '%s\n' "$L/locked/real" >>"$H/$SHARE/quickstart/.state-dirs"
  inst good --uninstall; chmod 700 "$L/locked"
  check "[$SH] uninstall with a noted directory under one that cannot be searched: refused, naming it and the note" 1 "$rc" "$out" \
    "cannot check $L/locked/real .*noted it in $H/$SHARE/quickstart/.state-dirs"
  truth "[$SH] that refused uninstall removed nothing (noted, unsearchable parent)" "$(kept; echo $?)"
  # a noted link loop: refused, for what it is (not a directory that cannot be searched)
  newhome; inst good --try "$REPOS"; qsrun destroy --yes; L="$TMP/xs/$HN"
  mkdir -p "$L"; ln -s "$L/loopb" "$L/loopa"; ln -s "$L/loopa" "$L/loopb"
  printf '%s\n' "$L/loopa" >>"$H/$SHARE/quickstart/.state-dirs"
  inst good --uninstall
  check "[$SH] uninstall with a noted link loop: refused, saying it is a loop of links" 1 "$rc" "$out" \
    "cannot check $L/loopa .*links that lead to each other.*remove that line from the note"
  truth "[$SH] ... and not that something cannot be searched or made readable" "$(! grep -q 'cannot be searched\|make it readable' <<<"$out"; echo $?)"
  truth "[$SH] that refused uninstall removed nothing (noted link loop)" "$(kept; echo $?)"
  # a noted path that is gone, under a directory that can be searched, is
  # passed over, directly or through a link
  newhome; inst good --try "$REPOS"; qsrun destroy --yes; L="$TMP/xs/$HN"
  mkdir -p "$L"; ln -s "$L/real" "$L/viadlink"
  printf '%s\n%s\n' "$L/real" "$L/viadlink" >>"$H/$SHARE/quickstart/.state-dirs"
  inst good --uninstall
  check "[$SH] uninstall with noted paths that are gone under a searchable directory (one through a link): done" 0 "$rc" "$out" "uninstall done"
  # LF_STATE_DIR of the uninstall's own run, absolute, not in the note (the
  # installed quickstart.sh run directly): refused
  newhome; inst good --try "$REPOS"; qsrun destroy --yes
  XENV=("LF_STATE_DIR=$TMP/xs/$HN/abs"); qsrun up --repos "$REPOS"; XENV=()
  : >"$H/$SHARE/quickstart/.state-dirs"
  inst good --uninstall
  check "[$SH] a quick start under an absolute LF_STATE_DIR the note lacks, uninstall without it: done (not seen)" 0 "$rc" "$out" "uninstall done"
  newhome; inst good --try "$REPOS"; qsrun destroy --yes
  XENV=("LF_STATE_DIR=$TMP/xs/$HN/abs"); qsrun up --repos "$REPOS"
  : >"$H/$SHARE/quickstart/.state-dirs"
  inst good --uninstall; XENV=()
  check "[$SH] ... uninstall with that LF_STATE_DIR: refused, the quick start is set up" 1 "$rc" "$out" "still set up"
  truth "[$SH] that refused uninstall removed nothing (absolute LF_STATE_DIR)" "$(kept; echo $?)"

  # --- the image build: the engine's own builder, whatever the caller set ------
  XENV=(DOCKER_DEFAULT_PLATFORM=linux/amd64 BUILDX_BUILDER=elsewhere DOCKER_BUILDKIT=0 BUILDKIT_PROGRESS=tty)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] build with DOCKER_DEFAULT_PLATFORM, BUILDX_BUILDER and DOCKER_BUILDKIT inherited" 0 "$rc" "$out" "up --repos"
  truth "[$SH] those variables are unset for the build, and the platform and builder are named" \
    "$(grep -qx 'env DOCKER_DEFAULT_PLATFORM=unset BUILDX_BUILDER=unset DOCKER_BUILDKIT=unset' "$(E)/build" && grep -q '^buildx build --builder default --platform linux/arm64 ' "$TMP/docker.log"; echo $?)"
  truth "[$SH] DOCKER_DEFAULT_PLATFORM is unset for the quick start too (the image is the engine's platform)" \
    "$(grep -qx 'ddp unset' "$H/qs.log" && ! grep -q '^ddp linux' "$H/qs.log"; echo $?)"
  qsrun up --repos "$REPOS"
  truth "[$SH] ... and when lanternfish-quickstart runs later with it set" "$([ "$rc" = 0 ] && ! grep -q '^ddp linux' "$H/qs.log"; echo $?)"
  XENV=(FD_CONTEXT=desktop-linux)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the builder is the current context's (desktop-linux)" 0 "$rc" "$out" "up --repos"
  truth "[$SH] built with --builder desktop-linux" "$(grep -q '^buildx build --builder desktop-linux ' "$TMP/docker.log"; echo $?)"
  XENV=(FD_NOBUILDX=1)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] no buildx: the classic builder, said so" 0 "$rc" "$out" "classic builder"
  truth "[$SH] classic: docker build --force-rm for linux/arm64, with DOCKER_BUILDKIT=0" \
    "$(grep -qx "build --force-rm --platform linux/arm64 --tag $TRYTAG --iidfile /.*/iid --file /.*/context/Dockerfile /.*/context" "$TMP/docker.log" && grep -qx 'env DOCKER_DEFAULT_PLATFORM=unset BUILDX_BUILDER=unset DOCKER_BUILDKIT=0' "$(E)/build" && named; echo $?)"
  XENV=(FD_ARCH=x86_64)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] an x86_64 engine gets the amd64 server archive, whatever the shell's machine" 0 "$rc" "$out" "$SRV_AMD"
  truth "[$SH] amd64 engine: built for linux/amd64" "$(grep -q '^buildx build --builder default --platform linux/amd64 ' "$TMP/docker.log" && named; echo $?)"
  # The wrapper sets LF_LFRG to the client it installed beside it, over a
  # caller's own.
  XENV=(LF_LFRG=/elsewhere/lfrg)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  truth "[$SH] a caller's LF_LFRG: the wrapper passes its own bin dir's lfrg" \
    "$(grep -qx "lfrg $H/.local/bin/lfrg" "$H/qs.log" && grep -qx "LF_LFRG='$H/.local/bin/lfrg'" "$H/.local/bin/lanternfish-quickstart"; echo $?)"
  XENV=(FD_LOADED="lanternfish/daemon:$V")
  newhome; : >"$TMP/docker.log"; g="$(getf good "$SRV_ARM")"; inst good --try "$REPOS"
  check "[$SH] an image of the same name already there: used as it is, said plainly" 0 "$rc" "$out" "already in this Docker engine.*not built again"
  check "[$SH] ... with its facts (commit feedface...)" 0 "$rc" "$out" "feedfacefeedface"
  truth "[$SH] ... no server archive fetched, no build, no tag" \
    "$([ "$(getf good "$SRV_ARM")" = "$g" ] && [ "$(builds)" = 0 ] && ! grep -q '^tag ' "$TMP/docker.log"; echo $?)"
  XENV=(FD_TAG_DURING_BUILD=1)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] an image takes the name during the build: left as it is" 0 "$rc" "$out" "appeared.*left as it is"
  truth "[$SH] ... it is not retagged, and the image built here is removed" \
    "$([ "$(cat "$(E)/tags/lanternfish_daemon_$V")" = "sha256:$(printf other | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-64)" ] && ! grep -q '^tag ' "$TMP/docker.log" && grep -qx "image rm --no-prune $TRYTAG" "$TMP/docker.log" && [ "$(ls "$(E)/ids" | grep -vxc "$(hx "$BASEREF")")" = 1 ] && [ "$(ls "$(E)/tags" | grep -vc '^debian')" = 1 ]; echo $?)"

  # --- a folder the engine does not see: found before anything is built or installed ---
  for how in denied empty; do
    XENV=(FD_SHARE=$how)
    newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
    check "[$SH] the engine does not see DIR ($how): refused, saying how to share it" 1 "$rc" "$out" \
      "the Docker engine .*$REPOS.*File sharing.*Colima.*colima start --mount.*Nothing was installed and nothing was started"
    check "[$SH] ... and that the base image this run pulled stays, with how to remove it" 1 "$rc" "$(grep 'error:' <<<"$out")" \
      "This run pulled the Debian base image $BASEREF; it stays in Docker, for a re-run (to remove it: docker image rm $BASEREF)"
    truth "[$SH] ... nothing built, nothing installed, no temporary directory" \
      "$([ "$(builds)" = 0 ] && nothing && empty "$TMP/t" && [ -e "$(E)/ran" ]; echo $?)"
  done
  check "[$SH] ... Colima's empty folder: the entries counted" 1 "$rc" "$out" "it lists 0 entries there, this machine 1"
  XENV=(FD_SHARE=fail)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the check container fails otherwise: refused, docker's answer named" 1 "$rc" "$out" \
    "could not check what the Docker engine lists in $REPOS: a container that lists it failed (docker run said: .*something else *)"
  truth "[$SH] ... nothing built, nothing installed" "$([ "$(builds)" = 0 ] && nothing; echo $?)"
  XENV=(FD_LOADED="$BASEREF")
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the base image there already: the folder checked, nothing pulled" 0 "$rc" "$out" "ok: the Docker engine lists the same entries in $REPOS as this machine does"
  truth "[$SH] ... with a one-shot container: no network, as the caller, read-only, removed, never pulling" \
    "$(! grep -q '^pull ' "$TMP/docker.log" && grep -qx "run --rm --pull never --network none --platform linux/arm64 --name lf-try-check-[0-9a-f]\\{16\\} --user $(id -u):$(id -g) --read-only --entrypoint /bin/ls --mount type=bind,\"src=$REPOS\",dst=/lf-repos,readonly $BASEREF -A1 /lf-repos" "$TMP/docker.log"; echo $?)"
  mkdir -p "$TMP/a,b \"c\"/r/.git"
  XENV=(FD_LOADED="$BASEREF")
  newhome; : >"$TMP/docker.log"; inst good --try "$TMP/a,b \"c\""
  check "[$SH] a DIR with a comma and a double quote is mounted as it is" 0 "$rc" "$out" "ok: the Docker engine lists the same entries in $TMP/a,b \"c\" as this machine does"
  XENV=(FD_LOADED="lanternfish/daemon:$V" FD_BUILD_FAIL=hub)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the image already there, Docker Hub out of reach: the folder checked with that image, the trial runs" 0 "$rc" "$out" "ok: the Docker engine lists the same entries in $REPOS as this machine does"
  truth "[$SH] ... nothing pulled, the check runs the image by its id, no base image named" \
    "$(! grep -q '^pull ' "$TMP/docker.log" && grep -q "^run --rm --pull never --network none .* --entrypoint /bin/ls --mount type=bind,\"src=$REPOS\",dst=/lf-repos,readonly sha256:$(hx "lanternfish/daemon:$V") -A1 /lf-repos\$" "$TMP/docker.log" && ! grep -q 'Debian base image' <<<"$out"; echo $?)"
  XENV=(FD_LOADED="lanternfish/daemon:$V" FD_SHARE=denied)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the image already there, DIR not shared: refused, no base image named" 1 "$rc" "$out" \
    "the Docker engine cannot see $REPOS.*File sharing.*Nothing was installed and nothing was started\$"
  truth "[$SH] ... nothing pulled, nothing installed" "$(! grep -q '^pull ' "$TMP/docker.log" && nothing; echo $?)"
  XENV=(FD_LOADED="lanternfish/daemon:$V" FD_SHARE=fail)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the image already there cannot list DIR: refused, docker's answer named" 1 "$rc" "$out" \
    "could not check what the Docker engine lists in $REPOS: a container that lists it failed (docker run said: .*something else *). Nothing was installed and nothing was started\$"
  XENV=(FD_BUILD_FAIL=ratelimit)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the pull of the base hits Docker Hub's rate limit: said, nothing built" 1 "$rc" "$out" "could not pull the Debian base image $BASEREF: Docker Hub's pull rate limit"
  # as many entries, other names: refused (the names are compared, not counted)
  XENV=(FD_SHARE=other)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the engine lists as many entries in DIR, other ones: refused" 1 "$rc" "$out" \
    "the Docker engine does not list the same entries in $REPOS as this machine does: it lists 1 entries there, this machine 1, not the same ones.*Nothing was installed"
  truth "[$SH] ... nothing built, nothing installed" "$([ "$(builds)" = 0 ] && nothing; echo $?)"
  # the DIR with a comma and a double quote, as docker reads --mount: the quote doubled
  XENV=(FD_LOADED="$BASEREF")
  newhome; : >"$TMP/docker.log"; inst good --try "$TMP/a,b \"c\""
  truth "[$SH] the DIR with a double quote: --mount's src quoted, its quote doubled" \
    "$([ "$rc" = 0 ] && grep -qF -- "--mount type=bind,\"src=$TMP/a,b \"\"c\"\"\",dst=/lf-repos,readonly " "$TMP/docker.log"; echo $?)"
  # the image already there, and the base too: the check of DIR fails, and
  # nothing is said of the base (this run pulls none without a build)
  XENV=(FD_LOADED="lanternfish/daemon:$V $BASEREF" FD_SHARE=denied)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the image and the base already there, DIR not shared: refused" 1 "$rc" "$out" "the Docker engine cannot see $REPOS"
  truth "[$SH] ... and the base image is not named (no build, nothing pulled)" "$(! grep -q 'Debian base image' <<<"$out" && ! grep -q '^pull ' "$TMP/docker.log"; echo $?)"
  XENV=()

  # --- the containerd image store: the engine's id is not buildx's --iidfile ------
  # (buildx writes the config digest there; the engine names the image by
  # its manifest digest). The image is found by its temporary name, and the
  # id the engine gives it is the one checked, named and recorded.
  cfgd="$(hx "$V $C linux/arm64")"; mand="$(hx "manifest $cfgd")"
  XENV=(FD_STORE=containerd)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] containerd image store, buildx: built and named" 0 "$rc" "$out" "built  *lanternfish/daemon:$V (sha256:$mand)"
  truth "[$SH] ... the name is on the engine's id (the manifest digest), not buildx's config digest" \
    "$([ "$(cat "$(E)/tags/lanternfish_daemon_$V" 2>/dev/null)" = "sha256:$mand" ] && grep -qx "tag sha256:$mand lanternfish/daemon:$V" "$TMP/docker.log"; echo $?)"
  truth "[$SH] ... built under a temporary name of its own, with the build's metadata" \
    "$(grep -qx "buildx build --builder default --platform linux/arm64 --load --provenance=false --sbom=false --progress=plain --tag lanternfish/daemon:$V-try\\.[0-9a-f]\\{16\\} --iidfile /.*/iid --metadata-file /.*/metadata.json --file /.*/context/Dockerfile /.*/context" "$TMP/docker.log"; echo $?)"
  truth "[$SH] ... one image, one name: the temporary name is gone, no untagged image is left" \
    "$([ "$(ls "$(E)/ids" | grep -vx "$(hx "$BASEREF")")" = "$mand" ] && [ "$(ls "$(E)/tags" | grep -v '^debian')" = "lanternfish_daemon_$V" ]; echo $?)"
  XENV=(FD_STORE=containerd FD_NOBUILDX=1)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] containerd image store, classic builder: built and named" 0 "$rc" "$out" "built  *lanternfish/daemon:$V (sha256:$mand)"
  truth "[$SH] ... under a temporary name, which is gone afterwards" \
    "$(grep -q "^build --force-rm --platform linux/arm64 --tag lanternfish/daemon:$V-try\\.[0-9a-f]\\{16\\} --iidfile " "$TMP/docker.log" && [ "$(cat "$(E)/tags/lanternfish_daemon_$V")" = "sha256:$mand" ] && ! ls "$(E)/tags" | grep -e '-try' >/dev/null; echo $?)"
  XENV=(FD_STORE=containerd FD_BAD_FACTS=arch)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] containerd image store, an image of another platform: refused, naming the engine's id" 1 "$rc" "$out" "the image built (sha256:$(hx "manifest $(hx "$V $C linux/s390x")")) is not this release's image.*platform is linux/s390x"
  check "[$SH] ... and that it is removed" 1 "$rc" "$out" "The image built (sha256:$(hx "manifest $(hx "$V $C linux/s390x")")) is removed"
  truth "[$SH] ... no image and no name left, nothing installed" "$(nobuilt && nothing; echo $?)"
  for st in containerd classic; do
    XENV=(FD_STORE=$st FD_IID_ODD=1)
    newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
    check "[$SH] the build reports an id the engine does not give its image ($st store): refused" 1 "$rc" "$out" "could not tell which image the build made"
    truth "[$SH] ... not named, the image under its temporary name removed, nothing installed" \
      "$(! named && nobuilt && nothing; echo $?)"
  done
  XENV=(FD_IID_ODD=1 FD_NOBUILDX=1)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the classic builder reports an id the engine does not give its image: refused" 1 "$rc" "$out" "could not tell which image the build made"
  # buildx's metadata: the image digest is the engine's id, but its config
  # digest is not the id the build reported: refused all the same
  XENV=(FD_STORE=containerd FD_META_ODD=1)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] containerd store, metadata whose config digest is not the reported id: refused" 1 "$rc" "$out" \
    "could not tell which image the build made: .*the id sha256:$mand, and the build reported sha256:$cfgd (its metadata: image sha256:$mand, config sha256:$(hx odd-config))"
  truth "[$SH] ... not named, the image removed, nothing installed" "$(! named && nobuilt && nothing; echo $?)"
  # the release's name removed by something else between the read-back and
  # the removal of the temporary name: the temporary name, now the image's
  # only one, is left (removing it would remove the image), and said
  XENV=(FD_DROP_NAME=1)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the release's name gone before the temporary name is removed: that name is left, and said" 0 "$rc" "$out" \
    "note: The build's temporary name lanternfish/daemon:$V-try\.[0-9a-f]\{16\} is left on the image sha256:$cfgd, its only name now; docker image rm lanternfish/daemon:$V-try\.[0-9a-f]\{16\} removes the name and the image"
  truth "[$SH] ... the image stays, under the temporary name; nothing is removed" \
    "$([ -f "$(E)/ids/$cfgd" ] && ls "$(E)/tags" | grep -e "-try\." >/dev/null && ! grep -q '^image rm' "$TMP/docker.log"; echo $?)"
  # the build gives back an image the engine held, unnamed: never removed
  # (removing the temporary name, its only one, would remove it)
  bi="$(hx "$V $C linux/arm64")"
  newhome; : >"$TMP/docker.log"; mkdir -p "$(E)/ids" "$(E)/tags"
  echo "linux|arm64|10001:10001|$V|$C|1765000000|2025-12-06T05:46:40Z|$LABELS" >"$(E)/ids/$bi"
  XENV=(FD_TAG_DURING_BUILD=1); inst good --try "$REPOS"
  check "[$SH] the build gives back an unnamed image the engine held, and the name is taken meanwhile: said, left" 0 "$rc" "$out" "was in this Docker engine before the build.*left as it is.*docker image rm lanternfish/daemon:$V-try\\.[0-9a-f]\\{16\\}"
  truth "[$SH] ... that image stays" "$([ -f "$(E)/ids/$bi" ] && ! grep -q '^image rm' "$TMP/docker.log"; echo $?)"
  XENV=()

  # --- an image of that name: kept, whatever docker can read of it ---------------
  # An image of that name without the quick start's TLS label (an earlier
  # version's, or not this project's): the quick start would refuse it, so
  # --try stops before any download, and the image keeps its name and id.
  XENV=(FD_LOADED="lanternfish/daemon:$V" "FD_LOADED_FACTS=linux|arm64||||||")
  newhome; : >"$TMP/docker.log"; g="$(gets good)"; inst good --try "$REPOS"
  check "[$SH] an image of that name with no User field and no labels: refused before any download" 1 "$rc" "$out" \
    "an image named lanternfish/daemon:$V is already in this Docker engine (sha256:[0-9a-f]*), without the label dev.lanternfish.quickstart-tls.*docker image rm lanternfish/daemon:$V, then run this again; nothing was downloaded"
  truth "[$SH] ... nothing fetched, it keeps its name and id: no build, no tag, nothing removed, nothing installed" \
    "$([ "$(gets good)" = "$g" ] && [ "$(cat "$(E)/tags/lanternfish_daemon_$V")" = "sha256:$(hx "lanternfish/daemon:$V")" ] && [ -f "$(E)/ids/$(hx "lanternfish/daemon:$V")" ] && [ "$(builds)" = 0 ] && ! grep -qE '^(tag|image rm|rm) ' "$TMP/docker.log" && nothing; echo $?)"
  XENV=(FD_LOADED="lanternfish/daemon:$V" "FD_LOADED_FACTS=linux|amd64|root|0.1.9|feedfacefeedfacefeedfacefeedfacefeedface|1|2025-01-01T00:00:00Z|org.opencontainers.image.version")
  newhome; inst good --try "$REPOS"
  check "[$SH] an earlier version's image under that name (no TLS label): refused, its facts named" 1 "$rc" "$out" \
    "without the label dev.lanternfish.quickstart-tls (version 0.1.9, commit feedface.*docker image rm lanternfish/daemon:$V"
  XENV=(FD_LOADED="lanternfish/daemon:$V" "FD_LOADED_FACTS=linux|amd64|root|0.1.9|feedfacefeedfacefeedfacefeedfacefeedface|1|2025-01-01T00:00:00Z|$LABELS")
  newhome; inst good --try "$REPOS"
  check "[$SH] another version, platform and user under that name, with the label: used, each difference named" 0 "$rc" "$out" \
    "differs from what this release builds: version 0.1.9 (this release's is $V); platform linux/amd64 (this release's is linux/arm64); user root (this release's is 10001:10001)"
  # An image of another version under its own name is never looked at.
  XENV=(FD_LOADED="lanternfish/daemon:0.1.0" "FD_LOADED_FACTS=linux|arm64|10001:10001|0.1.0|feedfacefeedfacefeedfacefeedfacefeedface|1|2025-01-01T00:00:00Z|")
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] lanternfish/daemon:0.1.0 in the engine: this release builds its own" 0 "$rc" "$out" "built  *lanternfish/daemon:$V"
  truth "[$SH] ... and leaves 0.1.0 alone" "$([ -f "$(E)/tags/lanternfish_daemon_0.1.0" ] && ! grep -E '^(tag|image rm|rm) ' "$TMP/docker.log" | grep '0\.1\.0' >/dev/null; echo $?)"
  XENV=(FD_LOADED="lanternfish/daemon:$V" FD_INSPECT_FAIL=facts)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] an image of that name whose facts cannot be read: used, not built over" 0 "$rc" "$out" "already in this Docker engine.*could not be read"
  truth "[$SH] ... no build, no tag" "$([ "$(builds)" = 0 ] && ! grep -qE '^(tag|image rm) ' "$TMP/docker.log"; echo $?)"
  XENV=(FD_INSPECT_FAIL=all)
  newhome; : >"$TMP/docker.log"; g="$(gets good)"; inst good --try "$REPOS"
  check "[$SH] image inspect fails other than with No such image: refused" 1 "$rc" "$out" "could not tell whether this Docker engine holds lanternfish/daemon:$V.*permission denied"
  truth "[$SH] ... before any download: nothing fetched, built or written" "$([ "$(gets good)" = "$g" ] && [ "$(builds)" = 0 ] && nothing; echo $?)"
  XENV=(FD_INSPECT_FAIL=name-after-build)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the name cannot be checked right before it is given: refused" 1 "$rc" "$out" "could not tell whether this Docker engine holds lanternfish/daemon:$V"
  truth "[$SH] ... no tag, the image built is removed, nothing installed" \
    "$(! grep -q '^tag ' "$TMP/docker.log" && ! named && nobuilt && nothing; echo $?)"
  XENV=(FD_INSPECT_FAIL=tmp-after-build)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the build's temporary name cannot be read after the build: refused, the image named as maybe left, with the command" 1 "$rc" "$out" \
    "could not tell whether this Docker engine holds $TRYTAG.*The image built may be left, under the temporary name $TRYTAG: docker could not say.*docker image rm $TRYTAG removes it"
  truth "[$SH] ... nothing removed that docker could not name, nothing installed" "$(! grep -q '^image rm' "$TMP/docker.log" && ! named && nothing; echo $?)"
  XENV=(FD_LS_FAIL=1)
  newhome; inst good --try "$REPOS"
  check "[$SH] the engine's images cannot be listed before the build: refused" 1 "$rc" "$out" "could not list the images"
  truth "[$SH] ... nothing built, nothing installed" "$([ ! -e "$(E)/build" ] && nothing; echo $?)"
  # the build gives back an image the engine held already (under another
  # name): it is never removed, whatever happens next
  bi="$(hx "$V $C linux/arm64")"
  XENV=(FD_TAG_DURING_BUILD=1)
  newhome; : >"$TMP/docker.log"; mkdir -p "$(E)/ids" "$(E)/tags"
  echo "linux|arm64|10001:10001|$V|$C|1765000000|2025-12-06T05:46:40Z|$LABELS" >"$(E)/ids/$bi"; echo "sha256:$bi" >"$(E)/tags/backup_1"
  inst good --try "$REPOS"
  check "[$SH] the image built was already there as backup:1, and the name is taken meanwhile" 0 "$rc" "$out" "appeared.*left as it is"
  truth "[$SH] ... backup:1 keeps its name and its image" \
    "$([ -f "$(E)/ids/$bi" ] && [ "$(cat "$(E)/tags/backup_1")" = "sha256:$bi" ] && rm_only_tmp && notry; echo $?)"
  bi="$(hx "$V $C linux/s390x")"
  XENV=(FD_BAD_FACTS=arch)
  newhome; : >"$TMP/docker.log"; mkdir -p "$(E)/ids" "$(E)/tags"
  echo "linux|s390x|10001:10001|$V|$C|1765000000|2025-12-06T05:46:40Z|$LABELS" >"$(E)/ids/$bi"; echo "sha256:$bi" >"$(E)/tags/backup_2"
  inst good --try "$REPOS"
  check "[$SH] a wrong image the engine held already (backup:2): refused" 1 "$rc" "$out" "platform is linux/s390x"
  truth "[$SH] ... backup:2 keeps its name and its image" \
    "$([ -f "$(E)/ids/$bi" ] && [ "$(cat "$(E)/tags/backup_2")" = "sha256:$bi" ] && ! named && nothing; echo $?)"

  # --- docker runs with only what chooses and reaches the engine -------------------
  XENV=(SOURCE_DATE_EPOCH=1 BUILDX_GIT_LABELS=full BUILDX_CONFIG=/nonexistent FOO_SECRET=x DOCKER_CONTEXT=default "http_proxy=http://127.0.0.1:9" NO_PROXY=localhost)
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] SOURCE_DATE_EPOCH, BUILDX_GIT_LABELS and more in the caller's environment: built as usual" 0 "$rc" "$out" "built  *lanternfish/daemon:$V"
  check "[$SH] ... docker got only the engine's and the proxies' variables, HOME, TMPDIR, its PATH and the installer's own BUILDX_CONFIG" \
    0 "$(! grep -qx 'bxcfg /nonexistent' "$(E)/build"; echo $?)" "$(cat "$(E)/build")" '^envnames BUILDX_CONFIG DOCKER_CONTEXT HOME NO_PROXY PATH TMPDIR http_proxy $'
  truth "[$SH] ... the image has the Dockerfile's created label and commit, a created date of today, and no git labels" \
    "$([[ "$(cat "$(E)/ids/$(cut -c8- "$(E)/tags/lanternfish_daemon_$V")")" == "linux|arm64|10001:10001|$V|$C|1765000000|$(date -u +%Y-%m-%d)T"*"|$LABELS" ]]; echo $?)"
  XENV=()

  # --- the build fails: the cause named, nothing installed, nothing started -----
  bfail() { # name, pattern, env...
    local name="$1" p="$2"
    shift 2
    XENV=("$@"); newhome; : >"$TMP/docker.log"
    inst good --try "$REPOS"
    check "[$SH] build fails ($name): the cause is named" 1 "$rc" "$out" "$p"
    check "[$SH] build fails ($name): says nothing was installed or started" 1 "$rc" "$out" "[Nn]othing was installed and nothing was started"
    truth "[$SH] build fails ($name): nothing written, no up, no image named, no image left, no temporary directory" \
      "$(nothing && ! named && nobuilt && ! grep -q '^compose up' "$TMP/docker.log" && empty "$TMP/t"; echo $?)"
    XENV=()
  }
  bfail "Docker Hub rate limit" "rate limit.*registry-1.docker.io" FD_BUILD_FAIL=ratelimit
  bfail "Docker Hub unreachable" "could not reach registry-1.docker.io (Docker Hub)" FD_BUILD_FAIL=hub
  bfail "Debian unreachable" "could not reach deb.debian.org (Debian" FD_BUILD_FAIL=debian
  bfail "disk full" "no space left on device" FD_BUILD_FAIL=disk
  bfail "git below the daemon's minimum" "git is missing or older than 2.46" FD_BUILD_FAIL=git
  bfail "another failure" "the image build failed" FD_BUILD_FAIL=other
  bfail "built but not loaded" "not in this Docker engine" FD_BUILD_FAIL=noload
  bfail "an image of another platform" "platform is linux/s390x, not linux/arm64" FD_BAD_FACTS=arch
  truth "[$SH] build of another platform: that image was removed (docker image rm --no-prune of its temporary name)" \
    "$(grep -qx "image rm --no-prune $TRYTAG" "$TMP/docker.log"; echo $?)"
  bfail "an image with another created label" "created label is 1, not 1765000000" FD_BAD_FACTS=created
  bfail "an image dated before the release's source date" "created 2001-01-01T00:00:00, before" FD_BAD_FACTS=date
  bfail "an image with a label more" "labels are .*com.example.extra" FD_BAD_FACTS=labels
  bfail "an image with no user" "user is (none), not 10001:10001" FD_BAD_FACTS=user
  bfail "output with escape sequences" "the image build failed" FD_BUILD_FAIL=escape
  truth "[$SH] the build's output reaches the terminal without escape sequences" \
    "$(! printf '%s' "$out" | LC_ALL=C grep "$(printf '\033')" >/dev/null; echo $?)"
  bfail "an image with another commit label" "commit label is fedcbafedcba.*, not $C" FD_BAD_FACTS=rev

  # --- the created date in the engine's local time: the instant is compared -------
  # The source date is 1765000000, 2025-12-06T05:46:40Z.
  local_now=$(date -u -d "@$(($(date +%s) - 25200))" +%Y-%m-%dT%H:%M:%S 2>/dev/null || date -u -r "$(($(date +%s) - 25200))" +%Y-%m-%dT%H:%M:%S)
  tzok() { # name, created, env...
    local name="$1" c="$2"
    shift 2
    XENV=(FD_CREATED="$c" "$@"); newhome; : >"$TMP/docker.log"
    inst good --try "$REPOS"
    check "[$SH] created $c ($name): accepted" 0 "$rc" "$out" "built  *lanternfish/daemon:$V"
    XENV=()
  }
  tzok "buildx, an engine at -07:00, today" "$local_now.014631093-07:00"
  tzok "classic builder on the containerd store, an engine at -07:00, today" "$local_now.5041266-07:00" FD_STORE=containerd FD_NOBUILDX=1
  tzok "buildx on the containerd store, -07:00" "$local_now.031022959-07:00" FD_STORE=containerd
  tzok "the day before by its digits, after by its instant" "2025-12-05T23:50:00-06:00"
  tzok "+14:00 across a year border" "2026-01-01T13:00:00+14:00"
  tzok "+05:45, the source date to the second" "2025-12-06T11:31:40+05:45"
  tzok "-00:00 (UTC, RFC 3339 4.3), the source date to the second" "2025-12-06T05:46:40-00:00"
  tzok "February 29 of a leap year" "2028-02-29T00:00:00Z"
  bfail "later digits, an earlier instant (+05:45)" "created 2025-12-06T05:45:00, before this release's source date (2025-12-06T05:46:40)" FD_CREATED=2025-12-06T11:30:00+05:45
  bfail "one second early at +14:00" "created 2025-12-06T05:46:39, before" FD_CREATED=2025-12-06T19:46:39.999999999+14:00
  bfail "one second early at -07:00" "created 2025-12-06T05:46:39, before" FD_CREATED=2025-12-05T22:46:39-07:00
  for c in 2026-12-17T11:20:08+5:45 2026-12-17T11:20:08+0545 2026-12-17T11:20:08+05:60 2026-12-17T11:20:08+24:00 \
    2026-12-17T11:20:08.0123456789Z 2026-12-17T11:20:08.Z 2026-12-17T11:20:08 2026-12-17T11:20:08z 2026-12-17t11:20:08Z \
    2026-12-17T11:20:08Z+01:00 "2026-12-17T11:20:08Z x" 2026-12-17T24:00:00Z 2026-12-17T11:60:00Z 2026-12-17T11:20:60Z \
    2026-13-17T11:20:08Z 2026-00-17T11:20:08Z 2026-12-00T11:20:08Z 2026-12-32T11:20:08Z 2027-02-29T11:20:08Z \
    2100-02-29T11:20:08Z 2026-04-31T11:20:08Z 2026-12-17T11:20:08-07:00:00 "2026-12-17 11:20:08Z" 2026-12-17T11:20:08+07; do
    bfail "created $c" "its created date ($(printf '%s' "$c" | sed 's/[].[*^$]/\\&/g')) is not an RFC 3339 date and time" "FD_CREATED=$c"
  done

  # --- what a failed build leaves: named, with how to remove it; none of ours ------
  bid="$(hx "$BASEREF")"
  only_base() { [ "$(ls "$(E)/ids" | tr '\n' ' ')" = "$bid " ] && [ "$(ls "$(E)/tags" | wc -l | tr -d ' ')" = 1 ] && [ -f "$(E)/ids/$bid" ]; }
  XENV=(FD_NOBUILDX=1 FD_BUILD_FAIL=debian); newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] classic build, Debian unreachable: it says the base it pulled stays, and how to remove it" 1 "$rc" "$out" \
    "pulled the Debian base image $BASEREF; it stays in Docker, for a re-run (to remove it: docker image rm $BASEREF)"
  check "[$SH] ... and that the classic builder's step images are removed" 1 "$rc" "$out" "step images (2) are removed"
  truth "[$SH] ... the step images are gone: the base is all that is left, nothing written, no temporary directory" \
    "$(only_base && nothing && empty "$TMP/t"; echo $?)"
  truth "[$SH] ... no build cache is claimed (the classic builder keeps its steps as images)" "$(! grep -q 'builder prune' <<<"$out"; echo $?)"
  XENV=(FD_NOBUILDX=1 FD_BUILD_FAIL=debian); newhome; : >"$TMP/docker.log"
  s1="$(hx "step1 $V")"; mkdir -p "$(E)/ids" "$(E)/tags" "$(E)/parent"; echo "linux|arm64||||||" >"$(E)/ids/$s1"; echo "$bid" >"$(E)/parent/$s1"
  inst good --try "$REPOS"
  check "[$SH] classic build, its first step cached from before: only this build's step image is removed, and counted" 1 "$rc" "$out" "step images (1) are removed"
  truth "[$SH] ... the step image the engine held before stays (docker image rm --no-prune)" \
    "$([ -f "$(E)/ids/$s1" ] && [ ! -f "$(E)/ids/$(hx "step2 $V")" ] && grep -q '^image rm --no-prune ' "$TMP/docker.log" && ! grep -qE '^image rm sha256' "$TMP/docker.log"; echo $?)"
  XENV=(FD_NOBUILDX=1 FD_BUILD_FAIL=debian FD_LOADED="$BASEREF"); newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] classic build, Debian unreachable, the base there before: the cause named" 1 "$rc" "$out" "could not reach deb.debian.org"
  truth "[$SH] ... no pull is claimed, the base is kept, the steps removed" "$(! grep -q 'pulled' <<<"$out" && only_base; echo $?)"
  XENV=(FD_NOBUILDX=1 FD_BUILD_FAIL=hub); newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] classic build, Docker Hub unreachable: the cause named" 1 "$rc" "$out" "could not reach registry-1.docker.io"
  truth "[$SH] ... no pull is claimed, nothing is left" "$(! grep -q 'pulled' <<<"$out" && empty "$(E)/ids"; echo $?)"
  XENV=(FD_BUILD_FAIL=debian); newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] buildx, Debian unreachable: it says the build cache stays, and how to remove it" 1 "$rc" "$out" \
    "Docker's build cache keeps what the build fetched and the steps it finished, for a re-run (docker builder du shows it; to remove it: docker builder prune, which empties the build cache of every project on this Docker engine, not only lanternfish's)"
  truth "[$SH] ... the base this run pulled (to check DIR) is named as staying, nothing else is left" \
    "$(grep -q 'This run pulled the Debian base image' <<<"$out" && nobuilt && nothing; echo $?)"
  XENV=(FD_NOBUILDX=1 FD_BAD_FACTS=arch); newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] classic build of another platform: the image built is said removed, after it was" 1 "$rc" "$out" "The image built (sha256:[0-9a-f]*) is removed"
  check "[$SH] ... and the base it pulled is named" 1 "$rc" "$out" "pulled the Debian base image $BASEREF"
  truth "[$SH] ... the image and the steps are gone, the base stays" "$(only_base && ! named; echo $?)"
  XENV=(FD_BAD_FACTS=arch FD_RM_FAIL=1); newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] the image built cannot be removed: said, with docker's answer and the command" 1 "$rc" "$out" \
    "The image built (sha256:[0-9a-f]*) could not be removed (docker image rm said: Error response from daemon: conflict.*); remove it with: docker image rm $TRYTAG"
  truth "[$SH] ... and it is not said to be removed" "$(! grep -qi 'image built.* is removed' <<<"$out"; echo $?)"

  # --- each guard of what a failed classic build removes, alone -------------------
  # A base pulled by digest on a graphdriver engine has no tag: only the base
  # exclusion keeps it (it was not there before, and nothing names it).
  s2="$(hx "step2 $V")"
  base_kept() { [ -f "$(E)/ids/$bid" ] && [ -f "$(E)/digests/$(printf '%s' "$BASEREF" | tr '/:@' '___')" ]; }
  XENV=(FD_NOBUILDX=1 FD_BUILD_FAIL=debian FD_BASE_DIGEST=1); newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] classic build, the base pulled by digest with no tag: the steps are removed" 1 "$rc" "$out" "step images (2) are removed"
  truth "[$SH] ... the base stays (it is the base, though nothing names it and it was not there before)" \
    "$(base_kept && [ "$(ls "$(E)/ids" | tr '\n' ' ')" = "$bid " ] && ! grep -q "^image rm .*sha256:$bid" "$TMP/docker.log"; echo $?)"
  XENV=(FD_NOBUILDX=1 FD_BUILD_FAIL=debian FD_BASE_DIGEST=1 FD_INSPECT_FAIL=base); newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] classic build, docker cannot say which image is the base: the step images are left, and said" 1 "$rc" "$out" \
    "The classic builder's step images are left: docker could not say which image is the Debian base image $BASEREF (docker image inspect said: permission denied[^)]*), and that one is never removed; docker image ls --all shows them"
  truth "[$SH] ... nothing is removed: the base and both steps stay" \
    "$(base_kept && [ -f "$(E)/ids/$(hx "step1 $V")" ] && [ -f "$(E)/ids/$s2" ] && ! grep -q '^image rm' "$TMP/docker.log"; echo $?)"
  check "[$SH] ... and, the base's state before the build unknown, it says the base stays if the build pulled it" 1 "$rc" "$out" \
    "If this run pulled the Debian base image $BASEREF, it stays in Docker (docker image ls shows it; to remove it: docker image rm $BASEREF)"
  # (the base is there, by digest, so the check of DIR can run)
  XENV=(FD_NOBUILDX=1 FD_BUILD_FAIL=debian FD_BASE_DIGEST=1 FD_INSPECT_ODD=base); newhome; : >"$TMP/docker.log"
  mkdir -p "$(E)/ids" "$(E)/digests"; echo "linux|arm64||||||" >"$(E)/ids/$bid"; echo "sha256:$bid" >"$(E)/digests/$(printf '%s' "$BASEREF" | tr '/:@' '___')"
  inst good --try "$REPOS"
  check "[$SH] classic build, docker's inspect of the base succeeds but gives no id: the step images are left, and said" 1 "$rc" "$out" \
    "The classic builder's step images are left: docker could not say which image is the Debian base image $BASEREF"
  truth "[$SH] ... nothing is removed: the base and both steps stay (no id)" \
    "$(base_kept && [ -f "$(E)/ids/$(hx "step1 $V")" ] && [ -f "$(E)/ids/$s2" ] && ! grep -q '^image rm' "$TMP/docker.log"; echo $?)"
  XENV=(FD_NOBUILDX=1 FD_BUILD_FAIL=debian FD_NAME_STEP=1); newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] classic build, something names a step image meanwhile: only the other step is removed, and counted" 1 "$rc" "$out" "step images (1) are removed"
  truth "[$SH] ... the named step keeps its image and its name" \
    "$([ -f "$(E)/ids/$s2" ] && [ "$(cat "$(E)/tags/someone_step_1")" = "sha256:$s2" ] && [ ! -f "$(E)/ids/$(hx "step1 $V")" ]; echo $?)"
  XENV=()

  # a failure once the image is built and named: what the build left is still said
  newhome; : >"$TMP/docker.log"; : >"$H/afile"
  XENV=(FD_NOBUILDX=1); inst good --try "$REPOS" --bin-dir "$H/afile/bin"; XENV=()
  check "[$SH] the build succeeded, then the install fails: it says the base it pulled stays" 1 "$rc" "$(grep 'error:' <<<"$out")" \
    "could not create $H/afile/bin.*pulled the Debian base image $BASEREF; it stays in Docker, for a re-run (to remove it: docker image rm $BASEREF)"
  truth "[$SH] ... and it removes nothing: the image is named, its steps stay" "$(named && rm_only_tmp; echo $?)"

  # --- the read-back after docker tag; each guard of what is removed, alone --------
  XENV=(FD_TAG_STEAL=1); newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] another image takes the name as docker tag runs: refused" 1 "$rc" "$out" "after docker tag, lanternfish/daemon:$V does not name the image built"
  truth "[$SH] ... that image keeps the name, nothing installed or started" \
    "$([ "$(cat "$(E)/tags/lanternfish_daemon_$V")" = "sha256:$(hx stolen)" ] && nothing && ! grep -q '^compose up' "$TMP/docker.log"; echo $?)"
  bi="$(hx "$V $C linux/s390x")"
  XENV=(FD_BAD_FACTS=arch); newhome; : >"$TMP/docker.log"; mkdir -p "$(E)/ids" "$(E)/tags"
  echo "linux|s390x|10001:10001|$V|$C|1765000000|2025-12-06T05:46:40Z|$LABELS" >"$(E)/ids/$bi"
  inst good --try "$REPOS"
  check "[$SH] the build gives back an untagged image the engine held already, and a check fails: refused" 1 "$rc" "$out" "platform is linux/s390x"
  truth "[$SH] ... that image is not removed (it was there before the build), and the message says so" \
    "$([ -f "$(E)/ids/$bi" ] && rm_only_tmp && grep -q 'was in this Docker engine before the build' <<<"$out"; echo $?)"
  XENV=(FD_BAD_FACTS=arch FD_NAME_BUILT=1); newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] something names the image built during the build, and a check fails: refused" 1 "$rc" "$out" "platform is linux/s390x"
  truth "[$SH] ... that image keeps its name and is not removed, and the message says so" \
    "$([ -f "$(E)/ids/$bi" ] && [ "$(cat "$(E)/tags/someone_else_1")" = "sha256:$bi" ] && rm_only_tmp && grep -q 'something names it now' <<<"$out"; echo $?)"
  XENV=()
  # buildx keeps its own state (instances, activity, build references) out of HOME
  newhome; : >"$TMP/docker.log"; inst good --try "$REPOS"
  check "[$SH] buildx: built and started" 0 "$rc" "$out" "up --repos"
  truth "[$SH] ... nothing under ~/.docker: the build's BUILDX_CONFIG is the installer's temporary one, and it is gone" \
    "$([ ! -e "$H/.docker" ] && grep -q "^bxcfg $TMP/t/lanternfish-install\.[A-Za-z0-9]*/buildx\$" "$(E)/build" && empty "$TMP/t"; echo $?)"

  # piped, as from curl
  newhome; pinst good --try "$REPOS"
  check "[$SH] piped (curl | sh -s -- --try DIR)" 0 "$rc" "$out" "lanternfish-quickstart up --repos $REPOS"
  truth "[$SH] piped: quickstart.sh read nothing from stdin" "$(grep -qx "stdin 0" "$H/qs.log"; echo $?)"
  newhome; pinst good
  check "[$SH] piped: client only" 0 "$rc" "$out" "linked"
  # a relative TMPDIR: the quick start's PATH still holds only absolute entries
  mkdir -p "$TMP/cwd/t-rel"; XENV=(TMPDIR=t-rel)
  newhome; inst good --try "$REPOS"
  check "[$SH] --try with a relative TMPDIR" 0 "$rc" "$out" "up --repos"
  truth "[$SH] relative TMPDIR: every entry of quickstart.sh's PATH is absolute" \
    "$(sed -n 's/^path //p' "$H/qs.log" | awk -F: 'NF == 0 { exit 1 } { for (i = 1; i <= NF; i++) if (substr($i, 1, 1) != "/") exit 1 }'; echo $?)"
  truth "[$SH] relative TMPDIR: the temporary directory is gone" "$(empty "$TMP/cwd/t-rel"; echo $?)"
  mkdir -p "$TMP/t:c"; XENV=("TMPDIR=$TMP/t:c")
  newhome; inst good --try "$REPOS"
  check "[$SH] --try with a ':' in TMPDIR: refused" 1 "$rc" "$out" "':'"
  truth "[$SH] ':' in TMPDIR: nothing written" "$(nothing && empty "$TMP/t:c"; echo $?)"
  XENV=()
  newhome; inst good --try "$REPOS" --port 9123
  check "[$SH] --try --port" 0 "$rc" "$out" "up --repos $REPOS --port 9123"
  truth "[$SH] --try --port: passed to up" "$(grep -qx "run up --repos $REPOS --port 9123" "$H/qs.log"; echo $?)"
  newhome; inst good --try "$REPOS" --dry-run
  check "[$SH] --try --dry-run: the plan names the image build" 0 "$rc" "$out" "builds a Docker image"
  check "[$SH] --try --dry-run: and the server archive" 0 "$rc" "$out" "$SRV_ARM"
  truth "[$SH] --try --dry-run wrote nothing, built nothing" "$(nothing && [ ! -e "$(E)/build" ]; echo $?)"
  newhome; inst backup
  check "[$SH] a manifest signed with the backup key" 0 "$rc" "$out" "linked"
  newhome; inst primaryonly
  check "[$SH] the backup key's signature, with only the primary key in the script: refused" 1 "$rc" "$out" "SIGNATURE CHECK FAILED"

  # --- refusals: nothing installed -----------------------------------------------
  refuse() { # scenario, pattern, args...
    local s="$1" p="$2"
    shift 2
    newhome; inst "$s" "$@"
    check "[$SH] refused: $s $*" 1 "$rc" "$out" "$p"
    truth "[$SH] refused, nothing installed, nothing built: $s $*" "$(nothing && [ ! -e "$(E)/build" ]; echo $?)"
  }
  refuse wrongkey "SIGNATURE CHECK FAILED"
  refuse wrongkey "SIGNATURE CHECK FAILED" --try "$REPOS"
  refuse nosig "download failed: .*MANIFEST.sig"
  refuse emptysig "SIGNATURE CHECK FAILED"
  refuse badmanifest "SIGNATURE CHECK FAILED"
  refuse wrongver "a rollback or a mix-up"
  refuse badclient "SHA-256 of lanternfish-client"
  refuse badqs "SHA-256 of lanternfish-quickstart" --try "$REPOS"
  refuse badserver "SHA-256 of $SRV_ARM" --try "$REPOS"
  refuse unstamped "stamped" --try "$REPOS"
  refuse noserver "no single entry for $SRV_ARM" --try "$REPOS"
  refuse nodockerfile "the server archive has no Dockerfile" --try "$REPOS"
  refuse dfversion "Dockerfile .*not stamped with version $V" --try "$REPOS"
  refuse dfbase "Dockerfile .*does not build on $BASEREF" --try "$REPOS"
  refuse dffrom2 "Dockerfile .*does not build on $BASEREF alone" --try "$REPOS"
  refuse dffromother "Dockerfile .*does not build on $BASEREF alone" --try "$REPOS"
  refuse dffromstage "Dockerfile .*does not build on $BASEREF alone" --try "$REPOS"
  refuse dffrom3 "Dockerfile .*does not build on $BASEREF alone" --try "$REPOS"
  refuse dffromlower "Dockerfile .*does not build on $BASEREF alone" --try "$REPOS"
  refuse dfargdup "Dockerfile .*does not build on $BASEREF alone" --try "$REPOS"
  refuse dfcommit39 "Dockerfile names no commit" --try "$REPOS"
  refuse dfcommit41 "Dockerfile names no commit" --try "$REPOS"
  refuse dfcommitupper "Dockerfile names no commit" --try "$REPOS"
  refuse dfnoepoch "Dockerfile names no source date" --try "$REPOS"
  refuse dfepochbad "Dockerfile names no source date" --try "$REPOS"
  for k in $HOSTILE; do
    case "$k" in
      symlink | hardlink | device) p="other than files and directories" ;;
      *) p="unsafe\|outside" ;;
    esac
    refuse "hc-$k" "$p"
    refuse "hq-$k" "$p" --try "$REPOS"
    refuse "hs-$k" "$p" --try "$REPOS"
  done
  # a release that also lists image archives (an offline hand-over): never fetched
  newhome; inst withimage --try "$REPOS"
  check "[$SH] a manifest that also lists image archives: built as ever" 0 "$rc" "$out" "up --repos"
  truth "[$SH] ... no image archive fetched" "$(! grep -q '^GET /withimage/lanternfish-daemon-' "$SRVLOG"; echo $?)"
  # each archive layer alone: the listing check before extraction ...
  CA="lanternfish-client-$V-$TGT.tar.gz" CT="lanternfish-client-$V-$TGT"
  layer lf_check_listing "$TMP/www/good/$CA" "$CT"
  check "[$SH] listing check alone: a good archive passes" 0 "$rc" "$out" "layer passed"
  for k in symlink hardlink device; do
    layer lf_check_listing "$TMP/www/hc-$k/$CA" "$CT"
    check "[$SH] listing check alone refuses: $k" 1 "$rc" "$out" "other than files and directories"
  done
  # ... and the check of the extracted tree, on an archive the listing check would refuse
  layer lf_extract "$TMP/www/good/$CA" "$CT"
  check "[$SH] extracted-tree check alone: a good archive passes" 0 "$rc" "$out" "layer passed"
  layer lf_extract "$TMP/www/hc-symlink/$CA" "$CT"
  check "[$SH] extracted-tree check alone refuses: symlink" 1 "$rc" "$out" "holds a link or special file"
  truth "[$SH] no hostile entry escaped" "$([ ! -e "$TMP/h/evil-dotdot" ] && [ ! -e "$TMP/evil-dotdot" ] && ! ls /tmp/evil-abs-* >/dev/null 2>&1; echo $?)"
  for a in --insecure --no-verify --skip-signature --allow-unsigned -k; do
    newhome; inst good "$a"
    check "[$SH] no flag skips the signature: $a" 1 "$rc" "$out" "unknown argument"
  done
  newhome; inst good --try
  check "[$SH] --try needs DIR" 1 "$rc" "$out" "try"
  newhome; inst good --try "$REPOS" --uninstall
  check "[$SH] --try with --uninstall: refused" 1 "$rc" "$out" "uninstall"
  newhome; inst good --port 9000
  check "[$SH] --port without --try: refused" 1 "$rc" "$out" "port"
  newhome; inst good --try "$REPOS" --port 80
  check "[$SH] --port below 1024: refused" 1 "$rc" "$out" "port"
  truth "[$SH] refused flags: nothing written" "$(nothing; echo $?)"

  # --- downgrade ------------------------------------------------------------------
  newhome; inst v3
  check "[$SH] $V3 installed" 0 "$rc" "$out" "linked"
  inst good
  check "[$SH] downgrade refused (client)" 1 "$rc" "$out" "refusing a downgrade"
  inst good --dry-run
  check "[$SH] dry run shows the downgrade verdict" 1 "$rc" "$out" "refusing a downgrade"
  newhome; inst v3 --try "$REPOS"
  check "[$SH] $V3 with --try" 0 "$rc" "$out" "up --repos"
  rm -rf "$H/$SHARE/client"; rm -f "$H/.local/bin/lfrg"
  inst good --try "$REPOS"
  check "[$SH] downgrade refused (quick start)" 1 "$rc" "$out" "refusing a downgrade"
  truth "[$SH] downgrade refused: the $V3 wrapper is untouched" "$(grep -q "quickstart/$V3/quickstart.sh" "$H/.local/bin/lanternfish-quickstart"; echo $?)"

  # --- foreign things at the targets ------------------------------------------------
  newhome; mkdir -p "$H/.local/bin"; ln -s /bin/ls "$H/.local/bin/lfrg"
  inst good
  check "[$SH] a foreign link at the target: refused" 1 "$rc" "$out" "did not make"
  truth "[$SH] foreign link kept, nothing installed" "$([ "$(readlink "$H/.local/bin/lfrg")" = /bin/ls ] && [ ! -e "$H/$SHARE" ]; echo $?)"
  newhome; mkdir -p "$H/.local/bin"; printf '#!/bin/sh\necho mine\n' >"$H/.local/bin/lanternfish-quickstart"
  inst good --try "$REPOS"
  check "[$SH] a foreign lanternfish-quickstart: refused" 1 "$rc" "$out" "did not make"
  truth "[$SH] foreign wrapper kept, nothing installed" "$(grep -q mine "$H/.local/bin/lanternfish-quickstart" && [ ! -e "$H/$SHARE" ]; echo $?)"

  # --- Docker and the machine, checked before any download -----------------------------
  pre() { # name, pattern, env..., --, args
    local name="$1" p="$2" g0
    shift 2
    XENV=()
    while [ "$1" != -- ]; do XENV+=("$1"); shift; done
    shift
    newhome; g0="$(gets good)"
    inst good "$@"
    check "[$SH] preflight: $name" 1 "$rc" "$out" "$p"
    truth "[$SH] preflight ($name): nothing downloaded, nothing written" "$([ "$(gets good)" = "$g0" ] && nothing; echo $?)"
    XENV=()
  }
  IPATH="$TMP/nodocker:/usr/bin:/bin:/usr/sbin:/sbin"
  if [ ! -e /usr/bin/docker ] && [ ! -e /bin/docker ] && [ ! -e /usr/sbin/docker ] && [ ! -e /sbin/docker ]; then
    pre "no docker on PATH" "Docker is not installed or not on your PATH.*Colima" -- --try "$REPOS"
  else
    echo "skip [$SH] no docker on PATH: this machine has docker in a system directory"
  fi
  mkdir -p "$TMP/cwd/planted"; cp "$TMP/fakebin/docker" "$TMP/cwd/planted/docker"
  IPATH="planted:.:/usr/bin:/bin:/usr/sbin:/sbin"
  if [ ! -e /usr/bin/docker ] && [ ! -e /bin/docker ]; then
    pre "a docker in a relative PATH entry is never used" "not on your PATH" -- --try "$REPOS"
  fi
  rm -rf "$TMP/cwd/planted"
  mkdir -p "$TMP/wwbin"; cp "$TMP/fakebin/docker" "$TMP/wwbin/docker"; chmod 0777 "$TMP/wwbin/docker"
  IPATH="$TMP/wwbin:/usr/bin:/bin:/usr/sbin:/sbin"
  pre "a docker writable by others" "writable by others" -- --try "$REPOS"
  mkdir -p "$TMP/wgbin"; cp "$TMP/fakebin/docker" "$TMP/wgbin/docker"
  # a group of this user's that is neither root's, admin, nor the user's own private group
  upg=""; [ "$(id -gn)" != "$(id -un)" ] || upg="$(id -g)"
  g="$(for x in $(id -G); do [ "$x" = 0 ] || [ "$x" = 80 ] || [ "$x" = "$upg" ] || { echo "$x"; break; }; done)"
  if [ -n "$g" ] && chgrp "$g" "$TMP/wgbin" "$TMP/wgbin/docker"; then
    chmod 0755 "$TMP/wgbin/docker"; chmod 0775 "$TMP/wgbin"
    IPATH="$TMP/wgbin:/usr/bin:/bin:/usr/sbin:/sbin"
    pre "a docker in a directory writable by its group" "writable by its group" -- --try "$REPOS"
    chmod 0755 "$TMP/wgbin"; chmod 0775 "$TMP/wgbin/docker"
    pre "a docker writable by its group" "writable by its group" -- --try "$REPOS"
  else
    echo "skip [$SH] a group-writable docker: this user has no group but root's, admin or its own"
  fi
  if [ -n "$upg" ] && chgrp "$upg" "$TMP/wgbin" "$TMP/wgbin/docker"; then
    chmod 0775 "$TMP/wgbin" "$TMP/wgbin/docker"
    IPATH="$TMP/wgbin:/usr/bin:/bin:/usr/sbin:/sbin"
    newhome; inst good --try "$REPOS"
    check "[$SH] a docker writable by the user's own private group (umask 002) is taken" 0 "$rc" "$out" "up --repos"
  else
    echo "skip [$SH] the user's own private group: this user's primary group is not named after it"
  fi
  if [ "$(uname -s)" = Darwin ] && id -G | tr ' ' '\n' | grep -x 80 >/dev/null && chgrp 80 "$TMP/wgbin" "$TMP/wgbin/docker"; then
    chmod 0775 "$TMP/wgbin" "$TMP/wgbin/docker"
    IPATH="$TMP/wgbin:/usr/bin:/bin:/usr/sbin:/sbin"
    newhome; inst good --try "$REPOS"
    check "[$SH] macOS: a docker writable by group admin (as Homebrew's bin is) is taken" 0 "$rc" "$out" "up --repos"
  else
    echo "skip [$SH] group admin: not macOS, or not a member of admin"
  fi
  IPATH="$TPATH"
  pre "engine unreachable (names Desktop, Colima and the service)" "not reachable.*Docker Desktop, colima start, or the docker service" FD_UNREACHABLE=1 -- --try "$REPOS"
  pre "no compose plugin (says where, for Colima too)" "compose plugin.*Colima.*cli-plugins" FD_NOCOMPOSE=1 -- --try "$REPOS"
  pre "Docker Engine 27 on Linux" "older than 28" FD_VERSION=27.5.1 -- --try "$REPOS"
  pre "an engine on s390x" "s390x" FD_ARCH=s390x -- --try "$REPOS"
  pre "no builder of the engine's own (buildx inspect fails)" "own builder" FD_NOBUILDER=1 -- --try "$REPOS"
  pre "the context's builder is not the docker driver" "own builder.*docker-container" FD_DRIVER=docker-container -- --try "$REPOS"
  pre "a context name docker should not give" "Docker context" "FD_CONTEXT=a b" -- --try "$REPOS"
  pre "DIR missing" "not a directory" -- --try "$TMP/no-such-dir"
  pre "DIR is a file" "not a directory" -- --try "$TMP/srv.py"
  pre "DIR with a newline" "control character" -- --try "$TMP/a
b"
  # a port in use (a listener of this test's own)
  pre "a port in use" "port $BUSY on 127.0.0.1 is in use.*--port" -- --try "$REPOS" --port "$BUSY"
  XENV=(FD_VERSION=27.5.1 "FD_OS=Docker Desktop")
  newhome; inst good --try "$REPOS"
  check "[$SH] Docker Desktop 27 is taken (the 28.0 rule is for Linux engines)" 0 "$rc" "$out" "up --repos"
  XENV=()
  # the port is the quick start's own: up decides
  newhome; mkdir -p "$H/.local/state/lanternfish-quickstart/lanternfish-quickstart"
  printf 'port=%s\n' "$BUSY" >"$H/.local/state/lanternfish-quickstart/lanternfish-quickstart/args"
  inst good --try "$REPOS" --port "$BUSY"
  check "[$SH] a port held by the existing quick start: left to up" 0 "$rc" "$out" "up --repos"

  # --- the caller's environment is not configuration -----------------------------------
  XENV=(LF_IMAGE=evil/image:1 LF_IMAGE_DIR=/nonexistent "XDG_DATA_HOME=$TMP/xdg" LANTERNFISH_BASE_URL=https://example.invalid LF_BASE_URL=https://example.invalid)
  newhome; inst good --try "$REPOS"
  check "[$SH] environment: LF_*, LANTERNFISH_* and XDG_DATA_HOME change nothing" 0 "$rc" "$out" "up --repos"
  truth "[$SH] environment: lanternfish/daemon:$V built and named, quickstart.sh saw LF_IMAGE and LF_IMAGE_DIR unset" \
    "$(named && [ ! -e "$TMP/xdg" ] && grep -qx 'lf_image unset' "$H/qs.log" && grep -qx "lf_image_dir unset" "$H/qs.log"; echo $?)"
  # --- no variable of the installer's own comes from the caller ------------------------
  # Every lf_* name in the script, set in the caller's environment to the
  # name of an image of the caller's (and, in a second round, to 1: every
  # flag on): a run that fails once its cleanup is armed (no signature) and
  # one that builds run the same docker commands and say the same as
  # without them, and the caller's image stays.
  lfnames=($(grep -o 'lf_[A-Za-z0-9_]*' "$TMP/s/good.sh" | sort -u))
  norm() { sed -e "s#$TMP/[^ ,\"')]*#P#g" -e 's/[0-9a-f]\{16\}/R/g'; }
  cwd0="$(ls -A "$TMP/cwd")"
  for sc in nosig good; do
    XENV=(FD_LOADED=victim/img:1)
    newhome; : >"$TMP/docker.log"; inst "$sc" --try "$REPOS"
    rc0=$rc; out0="$(norm <<<"$out")"; log0="$(norm <"$TMP/docker.log")"
    for val in victim/img:1 1; do
      XENV=(FD_LOADED=victim/img:1)
      for nm in "${lfnames[@]}"; do XENV+=("$nm=$val"); done
      newhome; : >"$TMP/docker.log"; inst "$sc" --try "$REPOS"
      truth "[$SH] the caller's lf_* variables (${#lfnames[@]}, set to $val; $sc): the same exit, output and docker commands as without them" \
        "$([ "$rc" = "$rc0" ] && [ "$(norm <<<"$out")" = "$out0" ] && [ "$(norm <"$TMP/docker.log")" = "$log0" ]; echo $?)"
      check "[$SH] ... the caller's image stays, and nothing is written where the installer runs" 0 \
        "$([ -f "$(E)/tags/victim_img_1" ] && [ "$(ls -A "$TMP/cwd")" = "$cwd0" ]; echo $?)" "tags: $(ls "$(E)/tags" | tr '\n' ' ') cwd: $(ls -A "$TMP/cwd" | tr '\n' ' ')" "tags"
    done
  done
  XENV=()
  XENV=()
  newhome; printf 'insecure\n' >"$H/.curlrc"
  out="$(cd "$TMP/cwd" && env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" $SH "$TMP/s/good.sh" 2>&1 </dev/null)" && rc=0 || rc=$?
  check "[$SH] ~/.curlrc is ignored (an untrusted certificate stays refused)" 1 "$rc" "$out" "download failed"
  truth "[$SH] ~/.curlrc: nothing installed" "$([ ! -e "$H/.local" ]; echo $?)"

}

# file_writes SCRIPT: the lines of a shell script where a builtin (printf,
# echo) writes into a file outside a subshell. Read line by line: a
# here-document is another script's text; a single-quoted text is an
# argument; a subshell is a line that begins with "(", or the lines from a "("
# that ends a line to the ")" that begins one; a group "{ ... } >FILE" counts
# for the builtins in it.
file_writes() {
  awk '
    function writes(s) { return s ~ /(^|[^A-Za-z0-9_])(printf|echo)([^A-Za-z0-9_]|$)/ }
    function tofile(s) { gsub(/[0-9]*>>?[ ]*\/dev\/null/, "", s); gsub(/[0-9]*>&[0-9-]/, "", s); return s ~ />/ }
    {
      if (here != "") { if ($0 == here) here = ""; next }
      line = $0
      if (match(line, /<<-?[ ]*[\047"]?[A-Za-z_]+/)) { here = substr(line, RSTART, RLENGTH); sub(/^<<-?[ ]*[\047"]?/, "", here) }
      gsub(/\047[^\047]*\047/, "\047\047", line)
      sub(/^[ \t]+/, "", line)
      if (line ~ /^#/) { here = ""; next }
      if (line ~ /^\)/ && sub_depth > 0) { sub_depth--; next }
      if (sub_depth == 0) {
        if (line == "{") { grp++; grp_at[grp] = NR; grp_w[grp] = 0 }
        else if (line ~ /^\}/ && grp > 0) {
          if (grp_w[grp] && tofile(line)) print grp_at[grp] ": a group that writes into a file: " $0
          grp--
        }
        else if (writes(line) && line !~ /^\(/) {
          if (tofile(line)) print NR ": " $0
          else if (grp > 0) grp_w[grp] = 1
        }
      }
      if (line ~ /^\($/ || line ~ /^\([ ]*#/ || line ~ /\($/ && line !~ /\$\($/) sub_depth++
    }
  ' "$1"
}

suite_signals() {
  local n f g s k l
  IPATH="$TPATH"
  XENV=()
  # A check that the installer knows what goes on needs a ps that lists the
  # arguments of a process; busybox sh runs its own ps, which does not. (It
  # then says what may be left, which the other checks hold it to.)
  local psok=1
  $SH -c 'ps -ww -o args= -p "$$"' >/dev/null 2>&1 || psok=0
  pstruth() { if [ "$psok" = 1 ]; then truth "$@"; else echo "skip $1: this shell's ps does not say"; fi; }
  # --- interrupted, then resumed ----------------------------------------------------------
  newhome
  # The wait below is for this run's fetch of the server archive: an
  # earlier fetch in the log (the previous shell's resumed run) would send
  # TERM during the checks before any download.
  : >"$SRVLOG.tmp"; grep -v "^GET /slow/" "$SRVLOG" >"$SRVLOG.tmp" || true; mv -f "$SRVLOG.tmp" "$SRVLOG"
  truth "[$SH] interrupted download: no earlier fetch of the server archive in the log" "$(! grep -q "^GET /slow/$SRV_ARM" "$SRVLOG"; echo $?)"
  set -m
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/slow.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  set +m
  for _ in $(seq 1 150); do grep -q "^GET /slow/$SRV_ARM" "$SRVLOG" && break; sleep 0.1; done
  sleep 0.3
  truth "[$SH] interrupted download: TERM is sent once the server archive's download has begun" \
    "$(grep -q "^GET /slow/$SRV_ARM" "$SRVLOG" && grep -q "download .*/slow/$SRV_ARM" "$TMP/int.out"; echo $?)"
  kill -TERM -- "-$n" 2>/dev/null || kill -TERM "$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  : >"$SRVLOG.tmp"; grep -v "^GET /slow/" "$SRVLOG" >"$SRVLOG.tmp" || true; mv -f "$SRVLOG.tmp" "$SRVLOG"
  truth "[$SH] interrupted during the server archive download: it stopped (exit $rc)" "$([ "$rc" != 0 ]; echo $?)"
  check "[$SH] TERM during a download: exit 143, and it says nothing was installed or started" 143 "$rc" "$(cat "$TMP/int.out")" "interrupted (TERM): nothing was installed and nothing was started"
  truth "[$SH] interrupted: nothing installed, nothing built, no temporary directory left" "$(nothing && [ ! -e "$(E)/build" ] && empty "$TMP/t"; echo $?)"
  rm -f "$TMP/www/slow/$SRV_ARM.slow"
  inst slow --try "$REPOS"
  check "[$SH] after the interruption, a re-run completes" 0 "$rc" "$out" "up --repos"
  truth "[$SH] ... and the padding is not in the build's context" "$([ "$(grep '^ctx ' "$(E)/build")" = "$CTX_WANT" ]; echo $?)"
  touch "$TMP/www/slow/$SRV_ARM.slow"
  # interrupted during the image build
  newhome; fdenv FD_BUILD_SLEEP=30; : >"$TMP/docker.log"
  set -m
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" FD_BUILD_SLEEP=30 $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  set +m
  for _ in $(seq 1 150); do [ -s "$(E)/build" ] && break; sleep 0.1; done
  sleep 0.3
  # (set -m: the job is its own process group; DFL: SIGINT at its default
  # even when this suite was started with it ignored)
  kill -INT -- "-$n" 2>/dev/null || kill -INT "$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  truth "[$SH] interrupted during the image build: it stopped (exit $rc)" "$([ "$rc" != 0 ] && [ -s "$(E)/build" ]; echo $?)"
  check "[$SH] INT during the build: exit 130, and it says nothing was installed or started" 130 "$rc" "$(cat "$TMP/int.out")" "interrupted (INT): nothing was installed and nothing was started"
  truth "[$SH] interrupted during the build: nothing installed, no image, no temporary directory left" \
    "$(nothing && ! named && nobuilt && empty "$TMP/t"; echo $?)"
  # the installer's shell alone stopped (not its process group): it stops the build
  newhome; fdenv FD_BUILD_SLEEP=3; : >"$TMP/docker.log"
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" FD_BUILD_SLEEP=3 $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  for _ in $(seq 1 150); do [ -s "$(E)/build" ] && break; sleep 0.1; done
  sleep 0.3
  kill -HUP "$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  check "[$SH] HUP to the installer alone during the build: exit 129, and the message" 129 "$rc" "$(cat "$TMP/int.out")" "interrupted (HUP): nothing was installed and nothing was started"
  sleep 4
  truth "[$SH] the installer alone stopped during the build: the build stopped too, no image left" \
    "$([ "$rc" != 0 ] && [ -s "$(E)/build" ] && nobuilt && ! named && nothing && empty "$TMP/t"; echo $?)"
  # A signal during the build, to the installer alone or to its process
  # group, with buildx (the build a child process of docker, which a TERM
  # to docker does not reach) and with the classic builder: the build is
  # stopped and waited for, and nothing it made is left, when the
  # installer exits or later.
  for bld in buildx classic; do
    for sg in INT TERM HUP; do
      for to in alone group; do
        xe=(FD_BUILD_SLEEP=3); [ "$bld" = buildx ] || xe+=(FD_NOBUILDX=1)
        newhome; fdenv "${xe[@]}"; : >"$TMP/docker.log"
        [ "$to" = alone ] || set -m
        (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
          CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" "${xe[@]}" $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
          >"$TMP/int.out" 2>&1 </dev/null) &
        n=$!
        set +m
        for _ in $(seq 1 150); do [ -s "$(E)/build" ] && break; sleep 0.1; done
        sleep 0.3
        if [ "$to" = alone ]; then kill -"$sg" "$n" 2>/dev/null || true; else kill -"$sg" -- "-$n" 2>/dev/null || true; fi
        wait "$n" && rc=0 || rc=$?
        case "$sg" in INT) w=130 ;; TERM) w=143 ;; HUP) w=129 ;; esac
        check "[$SH] $sg to the installer ($to) during the build ($bld): exit $w, and it says nothing was installed or started" "$w" "$rc" "$(cat "$TMP/int.out")" \
          "interrupted ($sg): nothing was installed and nothing was started"
        truth "[$SH] ... no image and no name left when it exits, nothing installed, no temporary directory" \
          "$(nobuilt && notry && ! named && nothing && empty "$TMP/t"; echo $?)"
        if [ "$bld:$to" = buildx:alone ]; then
          truth "[$SH] ... the build was stopped before it loaded anything: nothing to remove" "$(! grep -q '^image rm' "$TMP/docker.log"; echo $?)"
          pstruth "[$SH] ... and nothing is said to be still building" "$(! grep -q 'had not ended\|may still load' "$TMP/int.out"; echo $?)"
          sleep 3
          truth "[$SH] ... nor once the build's time is over (docker's child was stopped too)" "$(nobuilt && notry; echo $?)"
        fi
      done
    done
  done
  # the classic builder's steps made, then TERM or HUP to the process
  # group, which also ends the filters of the build's output: its steps
  # are still found (in docker's output as it came), removed and said
  for sg in TERM HUP; do
    newhome; fdenv FD_NOBUILDX=1 FD_STEPS_FIRST=1 FD_BUILD_SLEEP=5; : >"$TMP/docker.log"
    set -m
    (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
      CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
      >"$TMP/int.out" 2>&1 </dev/null) &
    n=$!
    set +m
    for _ in $(seq 1 150); do [ -f "$(E)/ids/$(hx "step2 $V")" ] && break; sleep 0.1; done
    sleep 0.5
    kill -"$sg" -- "-$n" 2>/dev/null || true
    wait "$n" && rc=0 || rc=$?
    check "[$SH] classic build, its steps made, $sg to the process group: the steps removed, and said" "$([ "$sg" = TERM ] && echo 143 || echo 129)" "$rc" "$(cat "$TMP/int.out")" \
      "interrupted ($sg): nothing was installed and nothing was started. The classic builder's unnamed step images (2) are removed"
    truth "[$SH] ... no step image left" "$(nobuilt; echo $?)"
  done
  # docker dies of the TERM, its build goes on and loads the image after
  # docker died: the installer waits for that end, then removes the image
  newhome; fdenv FD_BUILD_SLEEP=3 FD_PLUGIN=orphan; : >"$TMP/docker.log"
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  for _ in $(seq 1 150); do [ -s "$(E)/build" ] && break; sleep 0.1; done
  sleep 0.3
  kill -TERM "$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  o="$(cat "$TMP/int.out")"
  check "[$SH] the build loads its image after docker died of the TERM: the installer waited for it, and removed it" 143 "$rc" "$o" \
    "interrupted (TERM): nothing was installed and nothing was started. The image built (sha256:[0-9a-f]\{64\}) is removed"
  check "[$SH] ... saying that it stops docker and its child and waits" 143 "$rc" "$o" \
    "stopping docker (process [0-9]* and its child processes [0-9 ]*) and waiting for it to end, for 60 s at most"
  truth "[$SH] ... by its temporary name; no image and no name left, then or later" \
    "$(grep -qx "image rm --no-prune $TRYTAG" "$TMP/docker.log" && nobuilt && sleep 1 && nobuilt && notry; echo $?)"
  # the same, a build that takes long: TERM to the installer, then a second
  # signal, to its process group (a second Ctrl-C), ends the wait, and the
  # message names the temporary name and the command
  newhome; fdenv FD_BUILD_SLEEP=30 FD_PLUGIN=orphan; : >"$TMP/docker.log"
  set -m
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  set +m
  for _ in $(seq 1 150); do [ -s "$(E)/plugin" ] && break; sleep 0.1; done
  sleep 0.3
  t0=$SECONDS
  kill -TERM "$n" 2>/dev/null || true
  for _ in $(seq 1 50); do grep -q 'stopping docker' "$TMP/int.out" && break; sleep 0.1; done
  sleep 1.5
  kill -INT -- "-$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  o="$(cat "$TMP/int.out")"
  check "[$SH] a second signal ends the wait: exit 143, the temporary name and the command named" 143 "$rc" "$o" \
    "interrupted (TERM): nothing was installed and nothing was started. The build had not ended when this script stopped, and may still load its image under the temporary name $TRYTAG: docker image ls shows it, docker image rm $TRYTAG removes it"
  truth "[$SH] ... within seconds of the second signal (took $((SECONDS - t0)) s)" "$([ "$((SECONDS - t0))" -lt 10 ]; echo $?)"
  kill -KILL "$(cat "$(E)/plugin")" 2>/dev/null || true
  # the same, a real double Ctrl-C under a shell that runs no second trap
  # for INT while the first one's exit runs (bash): the first INT to the
  # installer alone, the second to its process group; the wait ends at once
  newhome; fdenv FD_BUILD_SLEEP=30 FD_PLUGIN=orphan; : >"$TMP/docker.log"
  set -m
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  set +m
  for _ in $(seq 1 150); do [ -s "$(E)/plugin" ] && break; sleep 0.1; done
  sleep 0.3
  kill -INT "$n" 2>/dev/null || true
  for _ in $(seq 1 50); do grep -q 'stopping docker' "$TMP/int.out" && break; sleep 0.1; done
  sleep 1.5
  t0=$SECONDS
  kill -INT -- "-$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  check "[$SH] INT, then INT to the process group: the wait ends, the temporary name named" 130 "$rc" "$(cat "$TMP/int.out")" \
    "interrupted (INT): nothing was installed and nothing was started. The build had not ended when this script stopped, and may still load its image under the temporary name $TRYTAG"
  truth "[$SH] ... within seconds of the second INT (took $((SECONDS - t0)) s)" "$([ "$((SECONDS - t0))" -lt 10 ]; echo $?)"
  kill -KILL "$(cat "$(E)/plugin")" 2>/dev/null || true
  # docker dies with its process group during a buildx build, the child
  # goes on unseen: its end is not known, and the temporary name is named.
  # The build loads its image only once the installer has ended. orphan:
  # docker is gone before the installer looks for it (which is held until
  # then); lost: docker is still there then, and dies while it looks.
  for pl in orphan lost; do
    newhome; fdenv FD_BUILD_WAIT=1 FD_PLUGIN="$pl"; : >"$TMP/docker.log"
    set -m
    (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
      CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
      >"$TMP/int.out" 2>&1 </dev/null) &
    n=$!
    set +m
    for _ in $(seq 1 600); do [ -e "$(E)/waiting" ] && break; sleep 0.1; done
    if [ "$pl" = orphan ]; then
      kill -STOP "$n" 2>/dev/null || true
      kill -TERM -- "-$n" 2>/dev/null || true
      dk="$(cat "$(E)/cli" 2>/dev/null)" || dk=''
      for _ in $(seq 1 600); do [ -n "$dk" ] && kill -0 "$dk" 2>/dev/null || break; sleep 0.1; done
      truth "[$SH] TERM to the group, buildx's child outlives docker: docker is gone before the installer looks" "$([ -n "$dk" ] && ! kill -0 "$dk" 2>/dev/null; echo $?)"
      kill -CONT "$n" 2>/dev/null || true
    else
      kill -TERM -- "-$n" 2>/dev/null || true
    fi
    wait "$n" && rc=0 || rc=$?
    # (Seen on macOS: 129, as after a HUP. Probably the system's own, which a
    # stopped process gets when others of its group end, and which a shell may
    # take first; that is not known.)
    w=143 sg=TERM
    [ "$pl:$(uname -s):$rc" != orphan:Darwin:129 ] || w=129 sg=HUP
    check "[$SH] TERM to the group, buildx's child outlives docker ($pl): the temporary name and its removal named" "$w" "$rc" "$(cat "$TMP/int.out")" \
      "interrupted ($sg): .* may still load its image under the temporary name $TRYTAG: docker image ls shows it, docker image rm $TRYTAG removes it"
    : >"$(E)/go"
    for _ in $(seq 1 600); do ls "$(E)/tags" | grep -e '-try\.' >/dev/null && break; sleep 0.1; done
    truth "[$SH] ... (and it did load: the message was true)" "$(ls "$(E)/tags" | grep -e '-try\.' >/dev/null; echo $?)"
  done
  # TERM to the installer alone just before the build's docker notes its
  # process id: that docker must not start once the installer has looked for
  # it, for nothing would stop it, and nobody would name its image. Two waits
  # planted in a copy of the script hold both at that moment.
  sed -e 's|if \[ -n "$1" \]; then echo "$$" >"$1"|if [ -n "$1" ]; then case " $* " in *" buildx build "*) : >"$HOME/starting"; while [ ! -e "$HOME/looked" ]; do sleep 0.1; done ;; esac; echo "$$" >"$1"|' \
    -e 's|^  lf_stop_bg$|  lf_stop_bg; : >"$HOME/looked"; sleep 2|' "$TMP/s/good.sh" >"$TMP/s/early.sh"
  truth "[$SH] the two waits are planted" "$([ "$(diff "$TMP/s/good.sh" "$TMP/s/early.sh" | grep -c '^>')" = 2 ]; echo $?)"
  newhome; fdenv FD_PLUGIN=orphan; : >"$TMP/docker.log"
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/early.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  for _ in $(seq 1 600); do [ -e "$H/starting" ] && break; sleep 0.1; done
  kill -TERM "$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  check "[$SH] TERM to the installer alone just before its build's docker starts: exit 143, and the message" 143 "$rc" "$(cat "$TMP/int.out")" \
    "interrupted (TERM): nothing was installed and nothing was started"
  truth "[$SH] ... that docker does not start any more, no image left" "$([ -e "$H/looked" ] && [ "$(builds)" = 0 ] && nobuilt; echo $?)"
  # docker still answers when the installer looks, but its child is not
  # found (docker was ending, and the child has another parent already):
  # the end of the build is not known, and the temporary name is named
  newhome; fdenv FD_BUILD_SLEEP=30 FD_PLUGIN=detached; : >"$TMP/docker.log"
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  for _ in $(seq 1 150); do [ -e "$(E)/building" ] && break; sleep 0.1; done
  kill -TERM "$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  o="$(cat "$TMP/int.out")"
  truth "[$SH] TERM, docker there but its child not found: docker is stopped, no child named, and the build goes on" \
    "$(grep -q 'stopping docker (process [0-9]*) and waiting' <<<"$o" && kill -0 "$(cat "$(E)/plugin")" 2>/dev/null; echo $?)"
  check "[$SH] ... the temporary name and its removal named" 143 "$rc" "$o" \
    "may still load its image under the temporary name $TRYTAG: docker image ls shows it, docker image rm $TRYTAG removes it"
  kill -KILL "$(cat "$(E)/plugin")" 2>/dev/null || true
  # docker is killed and its status noted, its child goes on (the script
  # still waits: the child holds the pipe of the build's output), then a
  # signal: docker's end is not the build's, and the temporary name is named
  newhome; fdenv FD_BUILD_SLEEP=30 FD_PLUGIN=orphan; : >"$TMP/docker.log"
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  for _ in $(seq 1 150); do [ -e "$(E)/building" ] && break; sleep 0.1; done
  kill -KILL "$(cat "$(E)/cli")" 2>/dev/null || true
  for _ in $(seq 1 150); do grep -qs . "$TMP/t"/lanternfish-install.*/bg.rc && break; sleep 0.1; done
  truth "[$SH] docker killed during the build, its child goes on: docker's status is noted, and the installer still waits" \
    "$(grep -qs . "$TMP/t"/lanternfish-install.*/bg.rc && kill -0 "$n" 2>/dev/null && kill -0 "$(cat "$(E)/plugin")" 2>/dev/null; echo $?)"
  kill -TERM "$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  check "[$SH] ... then TERM: the temporary name and its removal named" 143 "$rc" "$(cat "$TMP/int.out")" \
    "may still load its image under the temporary name $TRYTAG: docker image ls shows it, docker image rm $TRYTAG removes it"
  kill -KILL "$(cat "$(E)/plugin")" 2>/dev/null || true
  # --- a signal at a place where the installer has not noted yet what it
  # started, or is still removing it: each state is held there, by a file
  # bgi SCRIPT TO [FD_X=Y...]: starts the script's --try in the background
  # (its process id in n); TO: alone, or group (a job of its own); sgn SIG
  # sends to what TO says; await COND...: until it holds, 30 s at most
  # (outf: where its output goes; via: a command it is run through)
  local outf="$TMP/int.out" via=()
  bgi() {
    local s="$1"
    bgto="$2"
    shift 2
    newhome; fdenv "$@"; : >"$TMP/docker.log"
    [ "$bgto" = alone ] || set -m
    (cd "$TMP/cwd" && exec "${DFL[@]}" ${via[@]+"${via[@]}"} env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
      CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/$s.sh" --try "$REPOS" --port "$FREE" \
      >"$outf" 2>&1 </dev/null) &
    n=$!
    set +m
  }
  sgn() { if [ "$bgto" = alone ]; then kill -"$1" "$n" 2>/dev/null || true; else kill -"$1" -- "-$n" 2>/dev/null || true; fi; }
  await() { local i; for i in $(seq 1 300); do "$@" && return 0; sleep 0.1; done; return 1; }
  rcnoted() { grep -qs . "$TMP/t"/lanternfish-install.*/bg.rc; }
  local STILL="may still load its image under the temporary name $TRYTAG: docker image ls shows it, docker image rm $TRYTAG removes it"
  # The "late" script: what starts docker waits, while the file late is
  # there, just before it notes docker's process id (late.at: it is there).
  # The stand-in docker removes late at the cleanup's first image inspect.
  for w in "buildx build" pull; do
    awk -v f="$TMP/late" -v w="$w" '{ k = "/bin/sh -c \047"; i = index($0, k)
      if (i && /lf-docker/) { i += length(k); $0 = substr($0, 1, i - 1) "case \"$1 $*\" in */bg.pid*\" " w " \"*) : >" f ".at; while [ -e " f " ]; do sleep 0.1; done ;; esac; " substr($0, i); c++ }
      print } END { exit c != 1 }' "$TMP/s/good.sh" >"$TMP/s/late.sh" && rc=0 || rc=$?
    truth "[$SH] (the late script is made: $w)" "$rc"
    rm -f "$TMP/late.at"; : >"$TMP/late"
    x=FD_BUILD_SLEEP=1; [ "$w" != pull ] || x=FD_PULL_SLEEP=1
    bgi late alone FD_LATE="$TMP/late" "$x"
    await test -e "$TMP/late.at" || true
    mark sent
    sgn TERM
    wait "$n" && rc=0 || rc=$?
    check "[$SH] TERM just after docker $w is started, its process id not noted yet: exit 143, the message" 143 "$rc" "$(cat "$TMP/int.out")" \
      "interrupted (TERM): nothing was installed and nothing was started"
    rm -f "$TMP/late"
    sleep 1.5
    truth "[$SH] ... and docker $w did not run, then or later: nothing is left unsaid" \
      "$([ -e "$TMP/late.at" ] && ! grep -q "^$w " "$TMP/docker.log" && notry && { [ "$w" = pull ] || nobuilt; }; echo $?)"
  done
  # while the temporary name is removed, once the image has the release's name
  for to in alone group; do
    bgi good "$to" FD_HOLD=ask
    await test -e "$(E)/held" || true
    sgn TERM
    mark release
    wait "$n" && rc=0 || rc=$?
    check "[$SH] TERM ($to) while the build's temporary name is removed: exit 143, the image in place" 143 "$rc" "$(cat "$TMP/int.out")" \
      "in place: the image lanternfish/daemon:$V (sha256:[0-9a-f]*), which a re-run uses"
    truth "[$SH] ... the image keeps its name, and the temporary one is gone" "$([ -e "$(E)/held" ] && named && notry && rm_only_tmp; echo $?)"
  done
  # while the image built is removed: another one took the name meanwhile,
  # or a check of the image failed
  for x in FD_TAG_DURING_BUILD=1 FD_BAD_FACTS=user; do
    bgi good group "$x" FD_HOLD=rm
    await test -e "$(E)/held" || true
    sgn TERM
    mark release
    wait "$n" && rc=0 || rc=$?
    check "[$SH] TERM while the image built is removed ($x): exit 143, and it says that it is removed" 143 "$rc" "$(cat "$TMP/int.out")" \
      "interrupted (TERM): nothing was installed.*The image built (sha256:[0-9a-f]*) is removed"
    truth "[$SH] ... and it is" "$([ -e "$(E)/held" ] && notry && [ ! -e "$(E)/ids/$(hx "$V $C linux/arm64")" ]; echo $?)"
  done
  # ps does not answer (it fails, or prints nothing)
  for x in 'return 1' ':'; do
    awk -v b="$x" '/^lf_stop_bg\(\) \{$/ { print "ps() { " b "; }"; c++ } { print } END { exit c != 1 }' "$TMP/s/good.sh" >"$TMP/s/nops.sh"
    bgi nops alone FD_BUILD_SLEEP=30 FD_PLUGIN=orphan
    await test -e "$(E)/building" || true
    kill -KILL "$(cat "$(E)/cli")" 2>/dev/null || true
    await rcnoted || true
    sgn TERM
    wait "$n" && rc=0 || rc=$?
    check "[$SH] docker killed, its child goes on, ps does not answer ($x), TERM: the temporary name named" 143 "$rc" "$(cat "$TMP/int.out")" "$STILL"
    kill -KILL "$(cat "$(E)/plugin")" 2>/dev/null || true
  done
  # ... which does not matter once docker's status is 0: the build ended
  bgi nops alone FD_TAG_DURING_BUILD=1 FD_HOLD=rm-done
  await test -e "$(E)/held" || true
  sgn TERM
  mark release
  wait "$n" && rc=0 || rc=$?
  check "[$SH] TERM once the build ended well and its image is removed, no ps: exit 143" 143 "$rc" "$(cat "$TMP/int.out")" "interrupted (TERM)"
  pstruth "[$SH] ... and nothing is said to be still building" "$([ -e "$(E)/held" ] && notry && ! grep -q 'had not ended\|may still load' "$TMP/int.out"; echo $?)"
  # a build that failed and is gone, then a signal: no needless warning
  bgi good alone FD_BUILD_FAIL=other FD_HOLD=ask
  await test -e "$(E)/held" || true
  sgn TERM
  mark release
  wait "$n" && rc=0 || rc=$?
  check "[$SH] TERM after a failed build: exit 143" 143 "$rc" "$(cat "$TMP/int.out")" "interrupted (TERM): nothing was installed"
  pstruth "[$SH] ... and nothing is said to be still building" "$([ -e "$(E)/held" ] && ! grep -q 'had not ended\|may still load' "$TMP/int.out"; echo $?)"
  # docker has another child, and the build has another parent
  bgi good alone FD_BUILD_SLEEP=30 FD_PLUGIN=detached FD_OTHER=1
  await test -e "$(E)/building" || true
  sgn TERM
  wait "$n" && rc=0 || rc=$?
  o="$(cat "$TMP/int.out")"
  check "[$SH] TERM, docker has a child that is not the build: that child is stopped" 143 "$rc" "$o" "stopping docker (process [0-9]* and its child processes [0-9]*)"
  check "[$SH] ... and the temporary name is named: the build goes on" 143 "$rc" "$o" "$STILL"
  kill -KILL "$(cat "$(E)/plugin")" 2>/dev/null || true
  # the process id noted is another process's by now
  sleep 60 &
  o=$!
  bgi good alone FD_BUILD_SLEEP=30 FD_PLUGIN=orphan
  await test -e "$(E)/building" || true
  (echo "$o" >"$(echo "$TMP/t"/lanternfish-install.*/bg.pid)") 2>/dev/null ||
    truth "[$SH] there is a note of docker's process id to overwrite" 1
  sgn TERM
  wait "$n" && rc=0 || rc=$?
  check "[$SH] TERM, docker's process id is another process's by now: the temporary name named" 143 "$rc" "$(cat "$TMP/int.out")" "$STILL"
  pstruth "[$SH] ... and that process is left alone" "$(kill -0 "$o" 2>/dev/null; echo $?)"
  kill -KILL "$o" "$(cat "$(E)/cli")" "$(cat "$(E)/plugin")" 2>/dev/null || true
  wait "$o" 2>/dev/null || true
  # variant NAME KEY WHERE TEXT: NAME.sh is good.sh with the line TEXT before
  # or after its one line that holds KEY (after a statement cut by || at the
  # line's end: after the next line)
  variant() {
    KEY="$2" TEXT="$4" awk -v w="$3" 'BEGIN { k = ENVIRON["KEY"]; t = ENVIRON["TEXT"] }
      { i = index($0, k); if (i && w == "before") print t; print }
      p { p = 0; print t } i { c++; if (w == "after") { if (/\|\|$/) p = 1; else print t } }
      END { exit c != 1 }' "$TMP/s/good.sh" >"$TMP/s/$1.sh" && rc=0 || rc=$?
    truth "[$SH] (the script $1 is made: $2)" "$rc"
  }
  # HOLD: the script waits there (at.held) until at.go is there
  local HOLD=": >\"$TMP/at.held\"; while [ ! -e \"$TMP/at.go\" ]; do sleep 0.1; done"
  clean() { # nothing of the installer's own left: temporary, or beside what it installs
    empty "$TMP/t" && [ -z "$(find "$H" -name '.staging.*' -o -name '.lanternfish-install.*' -o -name '*.lanternfish-new' -o -name '.current.new')" ]
  }
  # a signal just after a directory is made (the script sends it to itself
  # there), or to the process group while mktemp runs, once it has made the
  # directory and before it has said so: the directory is removed
  for x in 'lf_tmp=$(lf_mktemp' 'lf_stage_c=$(lf_mktemp' 'lf_stage_b=$(lf_mktemp' 'lf_stage_q=$(lf_mktemp'; do
    variant tmpd "$x" after 'kill -TERM "$$"'
    bgi tmpd alone
    wait "$n" && rc=0 || rc=$?
    truth "[$SH] TERM just after $x...: exit $rc (wanted 143), and the directory is removed" "$([ "$rc" = 143 ] && clean; echo $?)"
    rm -rf "$TMP/t"/lanternfish-*
  done
  for x in "TERM 143 /t/lanternfish-" "TERM 143 /client/.staging." "INT 130 /client/.staging." "HUP 129 /client/.staging." \
    "TERM 143 /bin/.lanternfish-install." "TERM 143 /quickstart/.staging."; do
    read -r s w k <<<"$x"
    variant mkt 'lf_install_main() {' after "mktemp() { case \"\$*\" in *'$k'*) /bin/sh -c 'd=\$(mktemp \"\$@\"); kill -$s 0; sleep 0.2; printf \"%s\\n\" \"\$d\"' mktemp \"\$@\" ;; *) command mktemp \"\$@\" ;; esac; }"
    bgi mkt group
    wait "$n" && rc=0 || rc=$?
    truth "[$SH] $s to the group while mktemp makes $k*: exit $rc (wanted $w), and the directory is removed" "$([ "$rc" = "$w" ] && clean; echo $?)"
    rm -rf "$TMP/t"/lanternfish-*
  done
  # any signal just after a copy to be renamed into place is made (of a
  # link, of the wrapper, of current): the copy is removed
  for x in "TERM 143" "INT 130" "HUP 129"; do
    read -r s w <<<"$x"
    for k in 'ln -s "$1" "' ') >"$lf_new" ||' 'lf_put_current() {'; do
      l="kill -$s \"\$\$\""
      [ "$k" != 'lf_put_current() {' ] || l="mv() { kill -$s \"\$\$\"; command mv \"\$@\"; }"
      variant copy "$k" after "$l"
      bgi copy alone
      wait "$n" && rc=0 || rc=$?
      truth "[$SH] $s just after $k...: exit $rc (wanted $w), and the copy is removed" "$([ "$rc" = "$w" ] && [ -d "$H/.local/bin" ] && clean; echo $?)"
    done
    # a signal as the cleanup begins, and one at each rm -rf at its end: the
    # run was done, and the cleanup removes everything all the same
    variant early 'lf_cleanup() {' after "kill -$s \"\$\$\""
    variant rmsig 'lf_cleanup() {' after "rm() { if [ \"\$1\" = -rf ]; then /bin/sh -c 'kill -$s \"\$\$\"; exec rm \"\$@\"' rm \"\$@\"; else command rm \"\$@\"; fi; }"
    for k in early rmsig; do
      bgi "$k" alone
      wait "$n" && rc=0 || rc=$?
      truth "[$SH] $s in the cleanup ($k): exit $rc (wanted 0), nothing is left" "$([ "$rc" = 0 ] && clean; echo $?)"
      rm -rf "$TMP/t"/lanternfish-*
    done
  done
  # two runs at a time in one home: neither removes what the other is
  # making. The first is held as it puts current in place, or just before
  # it puts the client in place; the second runs from start to end meanwhile
  rm -f "$TMP/at.held" "$TMP/at.go"
  variant two 'lf_put_current() {' after "mv() { $HOLD; command mv \"\$@\"; }"
  bgi two alone
  await test -e "$TMP/at.held" || true
  inst good --bin-dir "$H/other"
  check "[$SH] a second run while the first puts current in place: it ends well" 0 "$rc" "$out" "^lanternfish-install: done"
  : >"$TMP/at.go"
  wait "$n" && rc=0 || rc=$?
  check "[$SH] ... and so does the first" 0 "$rc" "$(cat "$TMP/int.out")" "^lanternfish-install: done"
  truth "[$SH] ... nothing is left" "$(clean; echo $?)"
  rm -f "$TMP/at.held" "$TMP/at.go"
  variant two 'lf_intend client "$lf_dest"' before "$HOLD"
  bgi two alone
  await test -e "$TMP/at.held" || true
  inst good
  check "[$SH] a second run while the first unpacks the client: it ends well" 0 "$rc" "$out" "^lanternfish-install: done"
  truth "[$SH] ... and has left the first one's staging directory alone" "$(ls "$H/$SHARE/client"/.staging.*/* >/dev/null 2>&1; echo $?)"
  sgn TERM
  : >"$TMP/at.go"
  wait "$n" && rc=0 || rc=$?
  truth "[$SH] ... which the first removes itself (exit $rc, wanted 143)" "$([ "$rc" = 143 ] && clean; echo $?)"
  # --- the output is gone when the signal comes: the cleanup is done all
  # the same, and the exit status is the signal's. KIND SIG: pipe (its
  # reader has ended, as tee does at a Ctrl-C), shut (every write fails, with
  # no signal, as on a full disk: standard output is open for reading only),
  # full (the same with a full disk's own error; an extra where there is a
  # /dev/full, which macOS has not), tty (the terminal is closed, which sends
  # the HUP)
  [ -p "$TMP/fifo" ] || mkfifo "$TMP/fifo"
  gone_start() { # KIND FD_X=Y...: starts it with that output
    local kind="$1"
    shift
    rm -f "$TMP/int.out" "$TMP/hangup"
    outf="$TMP/int.out" via=()
    case "$kind" in
      pipe) cat "$TMP/fifo" >"$TMP/int.out" & r=$!; outf="$TMP/fifo" ;;
      shut) via=(/bin/sh -c 'exec "$@" 1</dev/null 2>&1' sh) ;;
      full) outf=/dev/full ;;
      tty) via=(python3 -I "$TMP/pty.py" "$TMP/hangup") ;;
    esac
    bgi "$gs" "$gto" "$@"
  }
  local gs=good gto=group
  noreader() { kill -KILL "$r" 2>/dev/null || true; wait "$r" 2>/dev/null || true; }
  local r
  local full=()
  [ ! -c /dev/full ] || full=("full TERM 143")
  for x in "pipe INT 130" "pipe TERM 143" "pipe HUP 129" "shut TERM 143" ${full[@]+"${full[@]}"} "tty HUP 129"; do
    read -r k s w <<<"$x"
    for g in building:FD_BUILD_SLEEP=30 running:FD_RUN_SLEEP=30 held:FD_HOLD=ask; do
      gone_start "$k" "${g#*:}"
      await test -e "$(E)/${g%%:*}" || true
      sleep 0.3
      case "$k" in
        pipe) noreader; sgn "$s" ;;
        shut | full) sgn "$s" ;;
        tty) : >"$TMP/hangup"; sleep 0.5 ;;
      esac
      mark release
      wait "$n" && rc=0 || rc=$?
      truth "[$SH] output gone ($k), $s, ${g%%:*}: exit $rc (wanted $w)" "$([ -e "$(E)/${g%%:*}" ] && [ "$rc" = "$w" ]; echo $?)"
      truth "[$SH] ... no temporary directory left, no image under the temporary name, no container, nothing installed" \
        "$(empty "$TMP/t" && notry && nothing && { [ "${g%%:*}" = held ] || nobuilt; } && { [ "${g%%:*}" != running ] || grep -q '^rm -f lf-try-check-' "$TMP/docker.log"; }; echo $?)"
      truth "[$SH] ... and the output was gone (no last message)" "$(! grep -qs interrupted "$TMP/int.out"; echo $?)"
      [ ! -e "$(E)/plugin" ] || kill -KILL "$(cat "$(E)/plugin")" 2>/dev/null || true
      rm -rf "$TMP/t"/lanternfish-*
    done
  done
  # no signal, and no message can be written: the installation is completed,
  # and no message is in a file or a name it made (bash 3.2, the /bin/sh of
  # macOS, writes such text with its next output). The second line holds on
  # every system: messages are written by lf_put alone
  gone_start shut
  wait "$n" && rc=0 || rc=$?
  truth "[$SH] output gone (shut), no signal: exit $rc (wanted 0), installed, and no message in what it wrote" \
    "$([ "$rc" = 0 ] && [ "$(cat "$H/$SHARE/client/current")" = "$V" ] && [ "$(sed -n 1p "$H/.local/bin/lanternfish-quickstart")" = '#!/bin/sh' ] \
      && named && notry && clean && ! grep -rqF 'lanternfish-install: ' "$H" && [ -z "$(find "$H" -name '*lanternfish-install:*')" ]; echo $?)"
  truth "[$SH] ... every message goes through lf_put" \
    "$(! grep -nE "(printf|echo) ['\"]?lanternfish-install:" "$TMP/s/good.sh" >&2; echo $?)"
  # ... and so is a write into a file that fails: no builtin writes into a
  # file outside a subshell
  truth "[$SH] ... no builtin writes into a file outside a subshell" \
    "$(! file_writes "$TMP/s/good.sh" | grep . >&2; echo $?)"
  # no signal, the reader of the output ends (install.sh | head): it ends at
  # its next message, as any program does, and leaves nothing half done
  gone_start pipe FD_HOLD=ask
  await test -e "$(E)/held" || true
  noreader
  mark release
  wait "$n" && rc=0 || rc=$?
  truth "[$SH] the reader of the output ends, no signal: exit $rc (wanted 141), no temporary directory or name left" \
    "$([ -e "$(E)/held" ] && [ "$rc" = 141 ] && empty "$TMP/t" && notry && nothing; echo $?)"
  rm -rf "$TMP/t"/lanternfish-*
  # ... and that a failure's message, the one of a quick start that did not
  # start, and one while installing are such messages too
  gone_start pipe FD_BUILD_FAIL=other FD_HOLD=ask
  await test -e "$(E)/held" || true
  noreader
  mark release
  wait "$n" && rc=0 || rc=$?
  truth "[$SH] the reader ends, then the build's failure is said: exit $rc (wanted 141), nothing left" \
    "$([ -e "$(E)/held" ] && [ "$rc" = 141 ] && clean && notry && nothing; echo $?)"
  gs=ends
  for x in 'lf_phase=install' 'if [ "$lf_rc" != 0 ]; then'; do
    rm -f "$TMP/at.held" "$TMP/at.go"
    if [ "$x" = lf_phase=install ]; then variant ends "$x" after "$HOLD"; else variant ends "$x" before "lf_rc=3; $HOLD"; fi
    gone_start pipe
    await test -e "$TMP/at.held" || true
    noreader
    : >"$TMP/at.go"
    wait "$n" && rc=0 || rc=$?
    truth "[$SH] the reader ends, then a message at $x: exit $rc (wanted 141), nothing of its own left" "$([ -e "$TMP/at.held" ] && [ "$rc" = 141 ] && clean; echo $?)"
    [ "$x" != lf_phase=install ] ||
      truth "[$SH] ... it stopped at that message: the client in place, no link" "$([ -d "$H/$SHARE/client/$V" ] && [ ! -L "$H/.local/bin/lfrg" ]; echo $?)"
  done
  # the signal that ended the reader comes a little after its end: the exit
  # status is the signal's (the script sends it, once it has met the pipe)
  variant ends 'lf_install_main() {' after 'sleep() { [ -z "${lf_pipe:-}" ] || kill -TERM "$$"; command sleep "$@"; }'
  gone_start pipe FD_HOLD=ask
  await test -e "$(E)/held" || true
  noreader
  mark release
  wait "$n" && rc=0 || rc=$?
  truth "[$SH] the reader ends, then TERM: exit $rc (wanted 143), nothing left" "$([ "$rc" = 143 ] && clean && notry; echo $?)"
  gs=good
  # the reader is gone and the cleanup has a message first (docker is there
  # to be stopped: the signal is the installer's alone)
  gto=alone
  gone_start pipe FD_BUILD_SLEEP=30
  await test -e "$(E)/building" || true
  noreader
  sgn TERM
  wait "$n" && rc=0 || rc=$?
  truth "[$SH] output gone, TERM to the installer alone during the build: exit $rc (wanted 143), docker stopped, nothing left" \
    "$([ "$rc" = 143 ] && clean && nobuilt && ! kill -0 "$(cat "$(E)/cli")" 2>/dev/null; echo $?)"
  gto=group
  # before any download, while buildx is asked for the engine's builder
  for x in "TERM 143" "HUP 129" "INT 130"; do
    read -r s w <<<"$x"
    gone_start pipe FD_HOLD=inspect
    await test -e "$(E)/held" || true
    noreader
    sgn "$s"
    mark release
    wait "$n" && rc=0 || rc=$?
    truth "[$SH] output gone, $s during buildx inspect: exit $rc (wanted $w), nothing left" "$([ -e "$(E)/held" ] && [ "$rc" = "$w" ] && clean && nothing; echo $?)"
    rm -rf "$TMP/t"/lanternfish-*
  done
  outf="$TMP/int.out" via=()
  # a signal to the installer alone during the check of DIR, after the
  # pull (which left its status): the check's docker is stopped and waited for
  newhome; fdenv FD_RUN_SLEEP=30; : >"$TMP/docker.log"
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" FD_RUN_SLEEP=30 $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  for _ in $(seq 1 150); do [ -e "$(E)/running" ] && break; sleep 0.1; done
  sleep 0.3
  t0=$SECONDS
  kill -TERM "$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  check "[$SH] TERM to the installer alone during the check of DIR: its docker stopped and waited for" 143 "$rc" "$(cat "$TMP/int.out")" \
    "stopping docker (process [0-9]*.*) and waiting for it to end"
  truth "[$SH] ... promptly (took $((SECONDS - t0)) s)" "$([ "$((SECONDS - t0))" -lt 10 ]; echo $?)"
  # a docker call of the cleanup that hangs: a second Ctrl-C stops it, and
  # the message says the check's container may be left
  newhome; fdenv FD_RUN_SLEEP=30 FD_RM_HANG=40; : >"$TMP/docker.log"
  set -m
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  set +m
  for _ in $(seq 1 150); do [ -e "$(E)/running" ] && break; sleep 0.1; done
  sleep 0.3
  kill -TERM -- "-$n" 2>/dev/null || true
  for _ in $(seq 1 50); do grep -q '^rm -f' "$TMP/docker.log" && break; sleep 0.1; done
  sleep 1
  t0=$SECONDS
  kill -INT -- "-$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  o="$(cat "$TMP/int.out")"
  ck="$(sed -n 's/^run .* --name \(lf-try-check-[0-9a-f]\{16\}\) .*/\1/p' "$TMP/docker.log")"
  check "[$SH] a hung docker rm in the cleanup, then INT to the group: it ends, naming the check's container" 143 "$rc" "$o" \
    "The check of the folder's container $ck may be left: docker ps --all shows it, docker rm -f $ck removes it"
  check "[$SH] ... and that the cleanup ended early" 143 "$rc" "$o" "the cleanup ended early: what is said above to be removed or left may not be so"
  truth "[$SH] ... within seconds of the INT (took $((SECONDS - t0)) s)" "$([ "$((SECONDS - t0))" -lt 10 ]; echo $?)"
  # the same with no second signal: it ends by itself (20 s)
  newhome; fdenv FD_RUN_SLEEP=30 FD_RM_HANG=60; : >"$TMP/docker.log"
  set -m
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  set +m
  for _ in $(seq 1 150); do [ -e "$(E)/running" ] && break; sleep 0.1; done
  sleep 0.3
  t0=$SECONDS
  kill -TERM -- "-$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  check "[$SH] a hung docker rm in the cleanup, no second signal: it ends by itself, and says so" 143 "$rc" "$(cat "$TMP/int.out")" \
    "docker did not answer within 20 s during the cleanup"
  truth "[$SH] ... after about 20 s (took $((SECONDS - t0)) s)" "$([ "$((SECONDS - t0))" -lt 35 ]; echo $?)"
  # sig_at SETTING MARK SIG: the installer (good.sh --try) as a job of its
  # own, with the fake's SETTING; SIG to its process group once the fake
  # has made the file MARK in its state; the output in $TMP/int.out, rc set
  sig_at() {
    newhome; fdenv "$1"; : >"$TMP/docker.log"
    set -m
    (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
      CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" "$1" $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
      >"$TMP/int.out" 2>&1 </dev/null) &
    n=$!
    set +m
    for _ in $(seq 1 150); do [ -e "$(E)/$2" ] && break; sleep 0.1; done
    sleep 0.3
    kill -"$3" -- "-$n" 2>/dev/null || kill -"$3" "$n" 2>/dev/null || true
    wait "$n" && rc=0 || rc=$?
  }
  # a signal while the container that lists DIR runs: removed by its name
  sig_at FD_RUN_SLEEP=30 running TERM
  ck="$(sed -n 's/^run .* --name \(lf-try-check-[0-9a-f]\{16\}\) .*/\1/p' "$TMP/docker.log")"
  check "[$SH] TERM during the check of DIR: exit 143, nothing installed, and the base this run pulled is named" 143 "$rc" "$(cat "$TMP/int.out")" \
    "interrupted (TERM): nothing was installed and nothing was started. This run pulled the Debian base image $BASEREF; it stays in Docker"
  truth "[$SH] ... the check's container is removed by its own name, nothing else" \
    "$([ -n "$ck" ] && grep -qx "rm -f $ck" "$TMP/docker.log" && [ "$(grep -c '^rm ' "$TMP/docker.log")" = 1 ] && nothing; echo $?)"
  # a signal while the base is pulled: the pull has ended when the script
  # exits, and the base, not there, is not named. Docker may be gone before
  # the script looks for it, and then "stopping docker" is not said: bash 5.2
  # lets INT reach a background docker, sh and dash make it ignore INT. So
  # the process is checked, not the message.
  sig_at FD_PULL_SLEEP=30 pulling INT
  o="$(cat "$TMP/int.out")"
  pull="$(cat "$(E)/pulling" 2>/dev/null)" || pull=''
  truth "[$SH] INT during the pull of the base: the pull has ended when the script exits" \
    "$([ -n "$pull" ] && ! kill -0 "$pull" 2>/dev/null; echo $?)"
  check "[$SH] ... nothing was installed or started, and no base image is named (none came)" 130 "$rc" "$o" \
    "interrupted (INT): nothing was installed and nothing was started\$"
  truth "[$SH] ... nothing built, nothing installed, no base image" "$([ "$(builds)" = 0 ] && nothing && nobuilt && [ ! -e "$(E)/ids/$(hx "$BASEREF")" ]; echo $?)"
  # a pull that does not stop: a second signal ends the wait, and the base
  # is named as maybe there
  newhome; fdenv FD_PULL_SLEEP=30 FD_PULL_IGNORE=1; : >"$TMP/docker.log"
  set -m
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  set +m
  for _ in $(seq 1 150); do [ -s "$(E)/pulling" ] && break; sleep 0.1; done
  sleep 0.3
  kill -TERM "$n" 2>/dev/null || true
  for _ in $(seq 1 50); do grep -q 'stopping docker' "$TMP/int.out" && break; sleep 0.1; done
  sleep 1.5
  kill -INT -- "-$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  check "[$SH] TERM during a pull that goes on, then a second signal: the base named as maybe in Docker" 143 "$rc" "$(cat "$TMP/int.out")" \
    "interrupted (TERM): nothing was installed and nothing was started. This run was pulling the Debian base image $BASEREF, and docker had not stopped: it may be in Docker, where it stays (docker image ls shows it; to remove it: docker image rm $BASEREF)"
  kill -KILL "$(cat "$(E)/pulling")" 2>/dev/null || true
  # sig_when SIG COND...: the installer (good.sh --try) as a job of its own, SIG to
  # its process group once COND holds; the output in $TMP/int.out, rc set
  sig_when() {
    local sg="$1"
    shift
    set -m
    (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
      CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
      >"$TMP/int.out" 2>&1 </dev/null) &
    n=$!
    set +m
    for _ in $(seq 1 300); do "$@" && break; sleep 0.05; done
    kill -"$sg" -- "-$n" 2>/dev/null || kill -"$sg" "$n" 2>/dev/null || true
    wait "$n" && rc=0 || rc=$?
  }
  # interrupted once docker tag has named the image: the image is in place, and said
  newhome; fdenv FD_TAG_SLEEP=after:30; : >"$TMP/docker.log"
  sig_when TERM named
  o="$(cat "$TMP/int.out")"
  check "[$SH] TERM just after docker tag named the image: exit 143, the image is named as in place" 143 "$rc" "$o" \
    "interrupted (TERM) before the files were installed; in place: the image lanternfish/daemon:$V (sha256:[0-9a-f]*), which a re-run uses. Nothing was started"
  truth "[$SH] ... it does not claim nothing was installed, and the image keeps its name" "$(! grep -q 'nothing was installed' <<<"$o" && named; echo $?)"
  # the same with the classic builder: the image is named, so its step images
  # (its parents) stay, and nothing is said removed
  newhome; fdenv FD_NOBUILDX=1 FD_TAG_SLEEP=after:30; : >"$TMP/docker.log"
  sig_when TERM named
  o="$(cat "$TMP/int.out")"
  check "[$SH] classic build, TERM just after docker tag named the image: exit 143, the image in place" 143 "$rc" "$o" \
    "interrupted (TERM) before the files were installed; in place: the image lanternfish/daemon:$V (sha256:[0-9a-f]*)"
  truth "[$SH] ... its step images stay, nothing is removed or said removed" \
    "$(named && [ -f "$(E)/ids/$(hx "step1 $V")" ] && [ -f "$(E)/ids/$(hx "step2 $V")" ] && rm_only_tmp && ! grep -qiE 'step images|names it now|image built' <<<"$o"; echo $?)"
  # interrupted while docker tag runs, before it named the image: nothing is in place
  newhome; fdenv FD_TAG_SLEEP=before:30; : >"$TMP/docker.log"
  sig_when TERM grep -q '^tag ' "$TMP/docker.log"
  check "[$SH] TERM while docker tag runs, before the name is given: nothing was installed" 143 "$rc" "$(cat "$TMP/int.out")" \
    "interrupted (TERM): nothing was installed and nothing was started"
  truth "[$SH] ... no name, the image built removed, nothing written" "$(! named && nobuilt && nothing; echo $?)"
  # interrupted while installing (removing a big stale staging directory of the
  # quick start's): the client and its link are in place, and said
  newhome; fdenv; : >"$TMP/docker.log"
  mkdir -p "$H/$SHARE/quickstart/.staging.old/d"
  (cd "$H/$SHARE/quickstart/.staging.old/d" && seq 1 30000 | xargs touch)
  sig_when TERM test -L "$H/.local/bin/lfrg"
  o="$(cat "$TMP/int.out")"
  check "[$SH] TERM while installing: exit 143, the client and its link named as in place" 143 "$rc" "$o" \
    "interrupted (TERM) while installing; in place: the image lanternfish/daemon:$V (sha256:[0-9a-f]*), which a re-run uses; the client in $H/$SHARE/client/$V; the link $H/.local/bin/lfrg. Nothing was started"
  truth "[$SH] ... the quick start is not named (it is not in place)" "$(! grep -q 'the quick start in' <<<"$o"; echo $?)"
  rm -rf "$H/$SHARE/quickstart/.staging.old"
  # interrupted while the quick start starts: the files are in place, and it says so
  newhome; fdenv; : >"$TMP/docker.log"
  set -m
  (cd "$TMP/cwd" && exec "${DFL[@]}" env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" FD_STATE="$TMP/engine/$HN" FQ_UP_SLEEP=30 $SH "$TMP/s/good.sh" --try "$REPOS" --port "$FREE" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  set +m
  for _ in $(seq 1 150); do grep -q '^run up' "$H/qs.log" 2>/dev/null && break; sleep 0.1; done
  sleep 0.3
  kill -TERM -- "-$n" 2>/dev/null || kill -TERM "$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  o="$(cat "$TMP/int.out")"
  check "[$SH] TERM while the quick start starts: exit 143, and what is in place is named" 143 "$rc" "$o" "interrupted (TERM) while the quick start was starting"
  check "[$SH] ... the client is named as installed" 143 "$rc" "$(grep 'interrupted (TERM)' <<<"$o")" "$H/$SHARE/client/"
  check "[$SH] ... and a re-run is said to continue" 143 "$rc" "$o" "run this installer again"
  check "[$SH] ... the lanternfish-quickstart wrapper is named too" 143 "$rc" "$(grep 'interrupted (TERM)' <<<"$o")" "$H/.local/bin/lanternfish-quickstart"
  truth "[$SH] ... and it does not claim nothing was installed" "$(! grep -q 'nothing was installed' <<<"$o"; echo $?)"
  truth "[$SH] ... no temporary directory left" "$(empty "$TMP/t"; echo $?)"
  inst good --try "$REPOS"
  check "[$SH] after that, a re-run completes" 0 "$rc" "$out" "already installed"
}

suite_rest() {
  local n f g s k l
  IPATH="$TPATH"
  XENV=()
  # the build's output: a carriage return is a line end, not a '?'; other control characters are
  newhome; fdenv FD_BUILD_CR=1; : >"$TMP/docker.log"
  XENV=(FD_BUILD_CR=1)
  inst good --try "$REPOS"
  XENV=()
  check "[$SH] build output: CR LF is one line end" 0 "$rc" "$out" "^  | step one\$"
  check "[$SH] build output: a lone CR ends a line" 0 "$rc" "$out" "^  | progress 50%\$"
  check "[$SH] build output: an escape is still made printable" 0 "$rc" "$out" "^  | ?\[1mbold\$"
  truth "[$SH] build output: no line ends in '?', none is empty" "$(! grep -qE '^  \| (.*\?)?$' <<<"$out"; echo $?)"
  # through the wrapper, the quick start names itself as the installer does
  newhome
  inst good --try "$REPOS"
  check "[$SH] the wrapper tells the quick start its name (lanternfish-quickstart)" 0 "$rc" "$(cat "$H/qs.log")" "^cmd lanternfish-quickstart\$"
  # the quick start fails to start: files stay, the message says how to go on
  newhome; XENV=(FQ_UP_RC=3)
  inst good --try "$REPOS"
  check "[$SH] up fails: the files stay and the message says how to resume" 3 "$rc" "$out" "lanternfish-quickstart up --repos $REPOS"
  check "[$SH] ... and says the build cache stays" 3 "$rc" "$(grep 'did not start' <<<"$out")" "Docker's build cache keeps what the build fetched.*docker builder prune, which empties the build cache of every project on this Docker engine, not only lanternfish's"
  # ... in a directory whose name needs quoting: the command printed pastes as it is
  newhome; mkdir -p "$TMP/my repos's/a/.git"; XENV=(FQ_UP_RC=3)
  inst good --try "$TMP/my repos's"
  check "[$SH] up fails, DIR with a space and a quote: the re-run command is quoted for the shell" 3 "$rc" "$(grep 'did not start' <<<"$out")" \
    "then run: lanternfish-quickstart up --repos '$TMP/my repos'\\\\''s' --port $FREE (or"
  l="$(grep 'did not start' <<<"$out" | sed -n "s/.*then run: lanternfish-quickstart \(.*\) (or this installer again).*/\1/p")"
  truth "[$SH] ... and a shell reads it back as the same arguments" "$([ "$(eval "printf '%s|' $l")" = "up|--repos|$TMP/my repos's|--port|$FREE|" ]; echo $?)"
  check "[$SH] ... the running line quotes it too" 3 "$rc" "$out" "running  *lanternfish-quickstart up --repos '$TMP/my repos'"
  XENV=()
  g="$(gets good)"
  inst good --try "$REPOS"
  check "[$SH] up fails, then a re-run: resumes" 0 "$rc" "$out" "already installed"
  truth "[$SH] resumed: nothing downloaded again but the manifest" "$([ "$(gets good)" = $((g + 2)) ]; echo $?)"

  # --- a cut-short script does nothing -----------------------------------------------------
  local size cut cuts
  size="$(wc -c <"$TMP/s/good.sh" | tr -d ' ')"
  last="$(tail -1 "$TMP/s/good.sh" | wc -c | tr -d ' ')"
  cuts="1 100 1000 3000 6000 9000 12000 15000 20000 25000 $((size / 2)) $((size - last - 1)) $((size - last)) $((size - last + 12)) $((size - last + 16)) $((size - last + 21)) $((size - 3)) $((size - 2))"
  # (size - 1 is the whole script but its final newline: it runs, as it should)
  n=0
  for cut in $cuts; do
    [ "$cut" -gt 0 ] && [ "$cut" -lt "$size" ] || continue
    newhome
    out="$(cd "$TMP/cwd" && head -c "$cut" "$TMP/s/good.sh" | env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" \
      CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" $SH -s -- --try "$REPOS" --port "$FREE" 2>&1)" && rc=0 || rc=$?
    nothing || { n=$((n + 1)); echo "    cut at $cut of $size wrote under HOME"; }
  done
  truth "[$SH] a script cut short anywhere does nothing" "$([ "$n" = 0 ]; echo $?)"
}

# a listening port of this test's own
python3 -I -c '
import socket, sys, time
s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen(8)
print(s.getsockname()[1], flush=True)
time.sleep(3600)' >"$TMP/busy.port" &
for _ in $(seq 1 100); do [ -s "$TMP/busy.port" ] && break; sleep 0.1; done
BUSY="$(cat "$TMP/busy.port")"
[ -n "$BUSY" ] || { echo "install-test.sh: no busy port" >&2; exit 1; }
# a port found free now (bound and released), below the ports a system gives
# to whoever asks for any (from 32768 on Linux, 49152 on macOS): a test
# server started meanwhile, here or in another run, does not get it
FREE="$(python3 -I -c '
import random, socket
for port in random.sample(range(20000, 32000), 200):
    s = socket.socket()
    try:
        s.bind(("127.0.0.1", port))
    except OSError:
        continue
    print(port)
    break')"
[ -n "$FREE" ] && [ "$FREE" != "$BUSY" ] || { echo "install-test.sh: no free port" >&2; exit 1; }

for SH in "${SHELLS[@]}"; do
  echo "== installer under $SH"
  for p in install signals rest; do
    [ -n "$PART" ] && [ "$PART" != "$p" ] || "suite_$p"
  done
done

echo "install-test.sh: $CHECKS checks, $FAILS failed (shells: ${SHELLS[*]})"
[ "$FAILS" = 0 ]
