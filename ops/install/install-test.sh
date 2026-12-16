#!/usr/bin/env bash
# Tests of the site installer, ops/install/install.sh.in, and its fill
# step, scripts/release-installer.sh.
#
# Everything is local. Releases are fixtures made here: fake client,
# quick-start and image archives, a MANIFEST signed with throwaway keys
# made in a temporary directory (ssh-keygen -Y). They are served over
# HTTPS from 127.0.0.1 by a small Python server, with a throwaway
# certificate that curl trusts through CURL_CA_BUNDLE. Each scenario is
# its own base URL, written into its own filled script by the fill step:
# the filled script has no test switch of any kind. Docker is a fake
# `docker` on the caller's PATH, and the fake quick-start script records
# how it was run. Nothing runs against a real Docker engine, the real
# HOME or the network.
#
# The installer runs under every POSIX shell found here: /bin/sh, dash
# and bash --posix, both as `sh install.sh ...` and piped
# (`cat install.sh | sh -s -- ...`, as from curl). Every run gets a fresh
# temporary HOME and a cleared environment (env -i).
#
# Needs python3, openssl, /usr/bin/curl and /usr/bin/ssh-keygen.
# Usage: ops/install/install-test.sh [--quick]   (--quick: /bin/sh only)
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
QUICK=0
[ "${1:-}" != --quick ] || QUICK=1

for t in python3 openssl; do
  command -v "$t" >/dev/null 2>&1 || { echo "install-test.sh: needs $t" >&2; exit 1; }
done
for t in /usr/bin/curl /usr/bin/ssh-keygen; do
  [ -x "$t" ] || { echo "install-test.sh: needs $t" >&2; exit 1; }
done
if [ "$(id -u)" = 0 ]; then
  echo "install-test.sh: run as a user other than root (the installer refuses root)" >&2
  exit 1
fi

TMP="$(mktemp -d)"
[ -d "$TMP" ] || exit 1
TMP="$(cd "$TMP" && pwd -P)"
SRV_PID="" PORT_PID=""
cleanup() {
  [ -z "$SRV_PID" ] || { kill "$SRV_PID" 2>/dev/null; wait "$SRV_PID" 2>/dev/null; } || true
  [ -z "$PORT_PID" ] || { kill "$PORT_PID" 2>/dev/null; wait "$PORT_PID" 2>/dev/null; } || true
  chmod -R u+rwX "$TMP" 2>/dev/null || true
  rm -rf "$TMP"
}
trap cleanup EXIT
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
(cd "$TMP/ca" && openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -keyout key.pem -out cert.pem -days 2 -subj /CN=127.0.0.1 \
  -addext "subjectAltName=IP:127.0.0.1" >/dev/null 2>&1) || { echo "install-test.sh: openssl could not make a certificate" >&2; exit 1; }

# --- fixture releases --------------------------------------------------------
# mkrel.py OUT VERSION [OPTION VALUE]...: a release directory. Options:
#   client-hostile KIND, qs-hostile KIND   symlink dotdot abs second hardlink device
#   qs-stamp VER      the version quickstart.sh is stamped with
#   manifest-version VER   line 1 of the MANIFEST
#   no-image ARCH     leave that image archive out of the release
#   big-image 1       2 MiB image archives (the slow scenario)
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
  printf 'stdin %%s\n' "${#stdin}"
  printf 'docker %%s\n' "$(command -v docker)"
} >>"$log"
docker version --format '{{.Server.Version}}' >/dev/null || { echo "fake quickstart: no docker" >&2; exit 4; }
st="${LF_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/lanternfish-quickstart}/${LF_PROJECT:-lanternfish-quickstart}"
case "${1:-}" in
  up)
    shift; port=8765
    while [ $# -gt 0 ]; do case "$1" in --port) port="$2"; shift ;; esac; shift; done
    mkdir -p "$st"; printf 'port=%%s\n' "$port" >"$st/args"
    echo "fake quickstart: up"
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

for arch in ("amd64", "arm64"):
    if opt.get("no-image") == arch:
        continue
    n = "lanternfish-daemon-%s-%s.tar.gz" % (ver, arch)
    body = ("image %s %s\n" % (ver, arch)).encode()
    if opt.get("big-image"):
        body = body + os.urandom(2 << 20)
    with open(os.path.join(out, n), "wb") as f:
        f.write(body)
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
  python3 -I "$TMP/mkrel.py" "$TMP/www/$s" "$ver" "$@"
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
mkrel badimage "$V" primary
for s in badclient badqs badimage; do
  case "$s" in
    badclient) for f in "$TMP/www/$s"/lanternfish-client-*; do printf 'x' >>"$f"; done ;;
    badqs) printf 'x' >>"$TMP/www/$s/lanternfish-quickstart-$V.tar.gz" ;;
    badimage) for f in "$TMP/www/$s"/lanternfish-daemon-*; do printf 'x' >>"$f"; done ;;
  esac
done
HOSTILE="symlink dotdot abs second hardlink device"
for k in $HOSTILE; do
  mkrel "hc-$k" "$V" primary client-hostile "$k"
  mkrel "hq-$k" "$V" primary qs-hostile "$k"
done
mkrel unstamped "$V" primary qs-stamp 0.1.9
mkrel noimage "$V" primary no-image arm64
mkrel slow "$V" primary big-image 1
touch "$TMP/www/slow/lanternfish-daemon-$V-arm64.tar.gz.slow"

# --- the HTTPS server ----------------------------------------------------------
cat >"$TMP/srv.py" <<'EOF'
import http.server, os, ssl, sys, time
root, cert, key, log = sys.argv[1:5]
class H(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a, **k):
        super().__init__(*a, directory=root, **k)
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
s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
s.socket = ctx.wrap_socket(s.socket, server_side=True)
print(s.server_address[1], flush=True)
s.serve_forever()
EOF
SRVLOG="$TMP/srv.log"
: >"$SRVLOG"
python3 -I "$TMP/srv.py" "$TMP/www" "$TMP/ca/cert.pem" "$TMP/ca/key.pem" "$SRVLOG" >"$TMP/srv.port" 2>"$TMP/srv.err" &
SRV_PID=$!
for _ in $(seq 1 100); do [ -s "$TMP/srv.port" ] && break; sleep 0.1; done
PORT="$(cat "$TMP/srv.port")"
[ -n "$PORT" ] || { echo "install-test.sh: the HTTPS server did not start" >&2; cat "$TMP/srv.err" >&2; exit 1; }
BASE="https://127.0.0.1:$PORT"
gets() { grep -c "^GET /$1/" "$SRVLOG" || true; }

# --- the fake docker ----------------------------------------------------------
# FD_VERSION (engine version), FD_OS (OperatingSystem), FD_ARCH
# (Architecture), FD_UNREACHABLE=1, FD_NOCOMPOSE=1, FD_LOADED (image names
# already loaded, space separated), FD_ROOT (DockerRootDir). Every call is
# logged to FD_LOG.
cat >"$TMP/fakebin/docker" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >>"${FD_LOG:-/dev/null}"
case "$*" in
  "version --format {{.Server.Version}}")
    [ "${FD_UNREACHABLE:-0}" = 1 ] && { echo "Cannot connect to the Docker daemon" >&2; exit 1; }
    echo "${FD_VERSION:-29.1.3}" ;;
  "info --format {{.OperatingSystem}}") echo "${FD_OS:-Debian GNU/Linux 13 (trixie)}" ;;
  "info --format {{.Architecture}}") echo "${FD_ARCH:-aarch64}" ;;
  "info --format {{.DockerRootDir}}") echo "${FD_ROOT:-/nonexistent-docker-root}" ;;
  "context inspect --format {{.Endpoints.docker.Host}}") echo "unix:///var/run/docker.sock" ;;
  "compose version"*) [ "${FD_NOCOMPOSE:-0}" = 1 ] && { echo "docker: 'compose' is not a docker command." >&2; exit 1; }; echo "Docker Compose version v2.40.3" ;;
  "image inspect "*)
    for n in ${FD_LOADED:-}; do [ "image inspect $n" = "$*" ] && exit 0; done
    exit 1 ;;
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

out="" rc=0 H=""
HN=0
newhome() { HN=$((HN + 1)); H="$TMP/h/$HN"; mkdir -p "$H"; }
XENV=()
inst() { # SCENARIO ARGS...: run the filled script of SCENARIO, as $SH, in $H
  local s="$1"
  shift
  out="$(cd "$TMP/cwd" && env -i HOME="$H" PATH="$IPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" ${XENV[@]+"${XENV[@]}"} \
    $SH "$TMP/s/$s.sh" "$@" 2>&1 </dev/null)" && rc=0 || rc=$?
}
pinst() { # the same, piped as from curl: cat script | sh -s -- ARGS
  local s="$1"
  shift
  out="$(cd "$TMP/cwd" && cat "$TMP/s/$s.sh" | env -i HOME="$H" PATH="$IPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" ${XENV[@]+"${XENV[@]}"} \
    $SH -s -- "$@" 2>&1)" && rc=0 || rc=$?
}
qsrun() { # ARGS...: run the installed lanternfish-quickstart in $H, from $TMP/cwd
  out="$(cd "$TMP/cwd" && env -i HOME="$H" PATH="$TPATH" FD_LOG="$TMP/docker.log" ${XENV[@]+"${XENV[@]}"} \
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
    LF_VERSION=$2 lf_bins=lfrg lf_stages="" lf_tmp=$3
    "$4" "$5" "$6" "$3" client
    echo "layer passed"' lf-layer "$TMP/s/lib.sh" "$V" "$d" "$1" "$2" "$3" 2>&1 </dev/null)" && rc=0 || rc=$?
}
nothing() { # nothing under $H but what the test put there
  [ ! -e "$H/.local" ] && [ ! -e "$H/qs.log" ]
}
SHARE=.local/share/lanternfish
IMG_ARM="lanternfish-daemon-$V-arm64.tar.gz"
IMG_AMD="lanternfish-daemon-$V-amd64.tar.gz"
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
frun --version "$V" --out "$fo/a.sh"
check "fill refuses: the committed allowed_signers lists no key yet" 1 "$rc" "$out" "no release key"
truth "fill refused: nothing written" "$([ ! -e "$fo/a.sh" ]; echo $?)"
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
for s in /bin/sh /bin/dash /usr/bin/dash "/bin/bash --posix"; do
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
hand "a fingerprint that is not the key's" "s|^  LF_PUBKEY_FPRS='SHA256:.|  LF_PUBKEY_FPRS='SHA256:x|" "fingerprint"
hand "one fingerprint for two keys" "s|^  LF_PUBKEY_FPRS='\([^ ]*\) .*'|  LF_PUBKEY_FPRS='\1'|" "fingerprint"
hand "a bad version" "s|^  LF_VERSION='.*'|  LF_VERSION='0.2.0-x'|" "version"
hand "a placeholder put back" "s|^  LF_BINARIES='.*'|  LF_BINARIES='@@CLIENT_BINARIES@@'|" "placeholder"

for s in v3 backup wrongkey nosig emptysig badmanifest badclient badqs badimage unstamped noimage slow; do
  fill "$s" "$V"
done
rm -f "$TMP/s/v3.sh"; fill v3 "$V3"
fill wrongver "$V"
for k in $HOSTILE; do fill "hc-$k" "$V"; fill "hq-$k" "$V"; done
# a script that lists only the primary key
fill primaryonly "$V" --allowed-signers "$K/primary_only"
rm -rf "$TMP/www/primaryonly"; cp -R "$TMP/www/backup" "$TMP/www/primaryonly"

# ===========================================================================
# The installer, under each shell
# ===========================================================================
SHELLS=()
[ -x /bin/sh ] && SHELLS+=("/bin/sh")
if [ "$QUICK" = 0 ]; then
  for d in /bin/dash /usr/bin/dash; do
    if [ -x "$d" ]; then SHELLS+=("$d"); break; fi
  done
  [ -x /bin/bash ] && SHELLS+=("/bin/bash --posix")
fi

suite() {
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
    "$("$H/.local/bin/lfrg" x 2>/dev/null | grep -qx "lfrg $V $TGT x"; echo $?)"
  truth "[$SH] client install: current is $V" "$([ "$(cat "$H/$SHARE/client/current")" = "$V" ]; echo $?)"
  truth "[$SH] client install: no quick start, no wrapper, no image" \
    "$([ ! -e "$H/$SHARE/quickstart" ] && [ ! -e "$H/.local/bin/lanternfish-quickstart" ] && [ ! -e "$H/$SHARE/images" ]; echo $?)"
  truth "[$SH] client install: the temporary directory is gone" "$([ -z "$(ls -A "$TMP/t")" ]; echo $?)"
  inst good
  check "[$SH] client re-run: already installed" 0 "$rc" "$out" "already installed"
  inst good --uninstall --dry-run
  check "[$SH] uninstall dry run" 0 "$rc" "$out" "would remove $H/.local/bin/lfrg"
  truth "[$SH] uninstall dry run removed nothing" "$([ -L "$H/.local/bin/lfrg" ] && [ -d "$H/$SHARE/client/$V" ]; echo $?)"
  inst good --uninstall
  check "[$SH] client uninstall" 0 "$rc" "$out" "removed $H/$SHARE/client"
  truth "[$SH] client uninstall: link and files gone" "$([ ! -e "$H/.local/bin/lfrg" ] && [ ! -L "$H/.local/bin/lfrg" ] && [ ! -e "$H/$SHARE/client" ]; echo $?)"
  # stale leftovers of an interrupted run do not block
  newhome; mkdir -p "$H/$SHARE/client/.staging.old1/x" "$H/.local/bin"
  ln -s /nonexistent "$H/.local/bin/.lfrg.lanternfish-new"
  inst good
  check "[$SH] leftovers of an interrupted run: install proceeds" 0 "$rc" "$out" "linked"
  truth "[$SH] leftovers: the old staging directory is removed" "$([ ! -e "$H/$SHARE/client/.staging.old1" ]; echo $?)"

  # --- --try ----------------------------------------------------------------
  newhome; : >"$TMP/docker.log"; g="$(gets good)"
  inst good --try "$REPOS"
  check "[$SH] --try: installs and starts the quick start" 0 "$rc" "$out" "lanternfish-quickstart up --repos $REPOS"
  check "[$SH] --try: says it loads a Docker image" 0 "$rc" "$out" "loads a Docker image"
  l="$(printf '%s\n' "$out" | grep -n 'loads a Docker image' | head -1 | cut -d: -f1 || true)"
  f="$(printf '%s\n' "$out" | grep -n "download .*$IMG_ARM" | head -1 | cut -d: -f1 || true)"
  truth "[$SH] --try: says so before the image download (lines $l < $f)" "$([ -n "$l" ] && [ -n "$f" ] && [ "$l" -lt "$f" ]; echo $?)"
  truth "[$SH] --try: client installed" "$([ -L "$H/.local/bin/lfrg" ]; echo $?)"
  truth "[$SH] --try: quick start in $SHARE/quickstart/$V" "$([ -x "$H/$SHARE/quickstart/$V/quickstart.sh" ] && [ -f "$H/$SHARE/quickstart/$V/compose.yaml" ]; echo $?)"
  truth "[$SH] --try: the engine's arch (arm64) image archive is placed" \
    "$([ -f "$H/$SHARE/images/$IMG_ARM" ] && [ "$(sha "$H/$SHARE/images/$IMG_ARM")" = "$(sha "$TMP/www/good/$IMG_ARM")" ] && [ ! -e "$H/$SHARE/images/$IMG_AMD" ]; echo $?)"
  truth "[$SH] --try: IMAGE-SHA256SUMS holds the signed manifest's line" \
    "$(grep -qx "$(grep "  $IMG_ARM\$" "$TMP/www/good/MANIFEST")" "$H/$SHARE/images/IMAGE-SHA256SUMS"; echo $?)"
  truth "[$SH] --try: the wrapper is a script, not a link, and execs the installed quickstart.sh" \
    "$([ -f "$H/.local/bin/lanternfish-quickstart" ] && [ ! -L "$H/.local/bin/lanternfish-quickstart" ] && [ -x "$H/.local/bin/lanternfish-quickstart" ] && grep -q "exec '$H/$SHARE/quickstart/$V/quickstart.sh' \"\$@\"" "$H/.local/bin/lanternfish-quickstart"; echo $?)"
  truth "[$SH] --try: quickstart.sh ran up --repos DIR" "$(grep -qx "run up --repos $REPOS" "$H/qs.log"; echo $?)"
  truth "[$SH] --try: quickstart.sh read nothing from stdin" "$(grep -qx "stdin 0" "$H/qs.log"; echo $?)"
  truth "[$SH] --try: quickstart.sh got LF_IMAGE unset and LF_IMAGE_DIR the images directory" \
    "$(grep -qx "lf_image unset" "$H/qs.log" && grep -qx "lf_image_dir $H/$SHARE/images" "$H/qs.log"; echo $?)"
  truth "[$SH] --try: quickstart.sh's docker is the caller's (through a private link)" \
    "$(grep -q "^docker /.*/docker\$" "$H/qs.log" && ! grep -q "^path .*$TMP/fakebin.*:/usr/bin" "$H/qs.log"; echo $?)"
  truth "[$SH] --try: quickstart.sh's PATH is the private link, the system directories, then docker's own directory" \
    "$(grep -qx "path /.*/docker-bin:/usr/bin:/bin:/usr/sbin:/sbin:$TMP/fakebin" "$H/qs.log"; echo $?)"
  truth "[$SH] --try: the temporary directory is gone" "$([ -z "$(ls -A "$TMP/t")" ]; echo $?)"
  truth "[$SH] --try: the engine was asked its version, compose and architecture" \
    "$(grep -q '^version --format' "$TMP/docker.log" && grep -q '^compose version' "$TMP/docker.log" && grep -q '^info --format {{.Architecture}}' "$TMP/docker.log"; echo $?)"
  truth "[$SH] --try: docker never loads, pulls or runs anything itself" \
    "$(! grep -qE '^(load|pull|run|image rm|rmi|tag|compose up)' "$TMP/docker.log"; echo $?)"
  g="$(gets good)"
  inst good --try "$REPOS"
  check "[$SH] --try re-run: safe" 0 "$rc" "$out" "already installed"
  check "[$SH] --try re-run: the image already in place is re-checked, not fetched" 0 "$rc" "$out" "$IMG_ARM is already in place"
  truth "[$SH] --try re-run: only MANIFEST and MANIFEST.sig fetched again" "$([ "$(gets good)" = $((g + 2)) ]; echo $?)"
  truth "[$SH] --try re-run: up again" "$([ "$(grep -c '^run up' "$H/qs.log")" = 2 ]; echo $?)"
  inst good --uninstall
  check "[$SH] uninstall refuses while a quick start is set up" 1 "$rc" "$out" "lanternfish-quickstart destroy"
  truth "[$SH] refused uninstall removed nothing" \
    "$([ -L "$H/.local/bin/lfrg" ] && [ -f "$H/.local/bin/lanternfish-quickstart" ] && [ -d "$H/$SHARE/quickstart/$V" ] && [ -f "$H/$SHARE/images/$IMG_ARM" ]; echo $?)"
  # a carried-in archive of another version stays, with its line
  { mkdir -p "$H/$SHARE/images" && printf 'carried\n' >"$H/$SHARE/images/lanternfish-daemon-0.0.1-arm64.tar.gz" &&
    printf '%s  %s\n' "$(sha "$H/$SHARE/images/lanternfish-daemon-0.0.1-arm64.tar.gz")" lanternfish-daemon-0.0.1-arm64.tar.gz >>"$H/$SHARE/images/IMAGE-SHA256SUMS"; } || true
  out="$(env -i HOME="$H" PATH="$TPATH" FD_LOG="$TMP/docker.log" "$H/.local/bin/lanternfish-quickstart" destroy --yes 2>&1 </dev/null)" && rc=0 || rc=$?
  check "[$SH] the wrapper runs the installed quick start (destroy)" 0 "$rc" "$out" "fake quickstart: destroyed"
  inst good --uninstall --dry-run
  check "[$SH] uninstall dry run covers the trial files" 0 "$rc" "$out" "would remove $H/.local/bin/lanternfish-quickstart"
  truth "[$SH] uninstall dry run removed nothing (trial)" "$([ -f "$H/.local/bin/lanternfish-quickstart" ] && [ -f "$H/$SHARE/images/$IMG_ARM" ]; echo $?)"
  inst good --uninstall
  check "[$SH] uninstall after destroy" 0 "$rc" "$out" "docker image rm lanternfish/daemon:$V"
  truth "[$SH] uninstall: client, quick start, wrapper and the installer's image archive are gone" \
    "$([ ! -e "$H/.local/bin/lfrg" ] && [ ! -e "$H/.local/bin/lanternfish-quickstart" ] && [ ! -e "$H/$SHARE/quickstart" ] && [ ! -e "$H/$SHARE/client" ] && [ ! -e "$H/$SHARE/images/$IMG_ARM" ]; echo $?)"
  truth "[$SH] uninstall: a carried-in archive and its line stay" \
    "$([ -f "$H/$SHARE/images/lanternfish-daemon-0.0.1-arm64.tar.gz" ] && grep -q '  lanternfish-daemon-0.0.1-arm64.tar.gz$' "$H/$SHARE/images/IMAGE-SHA256SUMS" && ! grep -q "  $IMG_ARM\$" "$H/$SHARE/images/IMAGE-SHA256SUMS"; echo $?)"
  # an archive changed since the install (not the recorded hash) stays
  newhome; inst good --try "$REPOS"; qsrun destroy --yes
  printf 'changed\n' >"$H/$SHARE/images/$IMG_ARM"
  inst good --uninstall
  check "[$SH] uninstall: an image archive whose hash is not the recorded one is left" 0 "$rc" "$out" "left $H/$SHARE/images/$IMG_ARM: it is not the file"
  truth "[$SH] uninstall: that archive is kept" "$(grep -qx changed "$H/$SHARE/images/$IMG_ARM"; echo $?)"

  # --- uninstall finds a quick start wherever its state is ---------------------
  set_up() { [ -f "$1/lanternfish-quickstart/args" ]; }
  kept() { [ -f "$H/.local/bin/lanternfish-quickstart" ] && [ -d "$H/$SHARE/quickstart/$V" ] && [ -f "$H/$SHARE/images/$IMG_ARM" ]; }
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
  chmod 000 "$TMP/xs/$HN/lanternfish-quickstart"
  inst good --uninstall
  check "[$SH] uninstall with an unreadable state directory: refused" 1 "$rc" "$out" "cannot check"
  truth "[$SH] that refused uninstall removed nothing (unreadable)" "$(kept; echo $?)"
  chmod 700 "$TMP/xs/$HN/lanternfish-quickstart"

  # --- an image archive placed by a run that stopped part way ------------------------
  newhome; mkdir -p "$H/$SHARE/images/IMAGE-SHA256SUMS"
  inst good --try "$REPOS"
  check "[$SH] IMAGE-SHA256SUMS is a directory: the run stops" 1 "$rc" "$out" "not a plain file"
  rmdir "$H/$SHARE/images/IMAGE-SHA256SUMS"
  inst good --uninstall
  check "[$SH] uninstall after a run that stopped after placing the image archive" 0 "$rc" "$out" "uninstall done"
  truth "[$SH] that image archive is removed too" "$([ ! -e "$H/$SHARE/images/$IMG_ARM" ]; echo $?)"
  # copies cut short (a killed run) are removed by the next run and by --uninstall
  newhome; inst good --try "$REPOS"; qsrun destroy --yes
  printf 'part' >"$H/$SHARE/images/.$IMG_AMD.lanternfish-new"
  inst good --try "$REPOS"
  check "[$SH] a re-run with a cut-short copy left in images" 0 "$rc" "$out" "up --repos"
  truth "[$SH] the re-run removed the cut-short copy" "$([ ! -e "$H/$SHARE/images/.$IMG_AMD.lanternfish-new" ]; echo $?)"
  qsrun destroy --yes
  printf 'part' >"$H/$SHARE/images/.$IMG_ARM.lanternfish-new"
  printf 'part' >"$H/$SHARE/images/IMAGE-SHA256SUMS.lanternfish-new"
  inst good --uninstall
  check "[$SH] uninstall with cut-short copies left in images" 0 "$rc" "$out" "uninstall done"
  truth "[$SH] uninstall removed them: nothing of the installer's is left" "$([ ! -e "$H/$SHARE" ]; echo $?)"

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
  truth "[$SH] relative TMPDIR: the temporary directory is gone" "$([ -z "$(ls -A "$TMP/cwd/t-rel")" ]; echo $?)"
  mkdir -p "$TMP/t:c"; XENV=("TMPDIR=$TMP/t:c")
  newhome; inst good --try "$REPOS"
  check "[$SH] --try with a ':' in TMPDIR: refused" 1 "$rc" "$out" "':'"
  truth "[$SH] ':' in TMPDIR: nothing written" "$(nothing && [ -z "$(ls -A "$TMP/t:c")" ]; echo $?)"
  XENV=()
  newhome; inst good --try "$REPOS" --port 9123
  check "[$SH] --try --port" 0 "$rc" "$out" "up --repos $REPOS --port 9123"
  truth "[$SH] --try --port: passed to up" "$(grep -qx "run up --repos $REPOS --port 9123" "$H/qs.log"; echo $?)"
  newhome; inst good --try "$REPOS" --dry-run
  check "[$SH] --try --dry-run: the plan names the image" 0 "$rc" "$out" "loads a Docker image"
  check "[$SH] --try --dry-run: and the archive" 0 "$rc" "$out" "$IMG_ARM"
  truth "[$SH] --try --dry-run wrote nothing" "$(nothing; echo $?)"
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
    truth "[$SH] refused, nothing installed: $s $*" "$(nothing; echo $?)"
  }
  refuse wrongkey "SIGNATURE CHECK FAILED"
  refuse wrongkey "SIGNATURE CHECK FAILED" --try "$REPOS"
  refuse nosig "download failed: .*MANIFEST.sig"
  refuse emptysig "SIGNATURE CHECK FAILED"
  refuse badmanifest "SIGNATURE CHECK FAILED"
  refuse wrongver "a rollback or a mix-up"
  refuse badclient "SHA-256 of lanternfish-client"
  refuse badqs "SHA-256 of lanternfish-quickstart" --try "$REPOS"
  refuse badimage "SHA-256 of lanternfish-daemon" --try "$REPOS"
  refuse unstamped "stamped" --try "$REPOS"
  refuse noimage "no single entry for $IMG_ARM" --try "$REPOS"
  for k in $HOSTILE; do
    case "$k" in
      symlink | hardlink | device) p="other than files and directories" ;;
      *) p="unsafe\|outside" ;;
    esac
    refuse "hc-$k" "$p"
    refuse "hq-$k" "$p" --try "$REPOS"
  done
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
  newhome; mkdir -p "$H/$SHARE/images"; printf 'other bytes\n' >"$H/$SHARE/images/$IMG_ARM"
  inst good --try "$REPOS"
  check "[$SH] a different file where the image archive goes: refused" 1 "$rc" "$out" "move it away"
  truth "[$SH] that file is kept" "$(grep -q 'other bytes' "$H/$SHARE/images/$IMG_ARM"; echo $?)"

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
    pre "no docker on PATH" "Docker is not installed or not on your PATH" -- --try "$REPOS"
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
  if [ "$(uname -s)" = Darwin ] && id -G | tr ' ' '\n' | grep -qx 80 && chgrp 80 "$TMP/wgbin" "$TMP/wgbin/docker"; then
    chmod 0775 "$TMP/wgbin" "$TMP/wgbin/docker"
    IPATH="$TMP/wgbin:/usr/bin:/bin:/usr/sbin:/sbin"
    newhome; inst good --try "$REPOS"
    check "[$SH] macOS: a docker writable by group admin (as Homebrew's bin is) is taken" 0 "$rc" "$out" "up --repos"
  else
    echo "skip [$SH] group admin: not macOS, or not a member of admin"
  fi
  IPATH="$TPATH"
  pre "engine unreachable" "not reachable" FD_UNREACHABLE=1 -- --try "$REPOS"
  pre "no compose plugin" "compose plugin" FD_NOCOMPOSE=1 -- --try "$REPOS"
  pre "Docker Engine 27 on Linux" "older than 28" FD_VERSION=27.5.1 -- --try "$REPOS"
  pre "an engine on s390x" "s390x" FD_ARCH=s390x -- --try "$REPOS"
  pre "DIR missing" "not a directory" -- --try "$TMP/no-such-dir"
  pre "DIR is a file" "not a directory" -- --try "$TMP/srv.py"
  pre "DIR with a newline" "control character" -- --try "$TMP/a
b"
  # a port in use (a listener of this test's own)
  pre "a port in use" "port $BUSY on 127.0.0.1 is in use.*--port" -- --try "$REPOS" --port "$BUSY"
  XENV=(FD_VERSION=27.5.1 "FD_OS=Docker Desktop")
  newhome; inst good --try "$REPOS"
  check "[$SH] Docker Desktop 27 is taken (the 28.0 rule is for Linux engines)" 0 "$rc" "$out" "up --repos"
  XENV=(FD_ARCH=x86_64)
  newhome; inst good --try "$REPOS"
  check "[$SH] an x86_64 engine gets the amd64 image, whatever the shell's machine" 0 "$rc" "$out" "$IMG_AMD"
  truth "[$SH] amd64 engine: the amd64 archive is placed" "$([ -f "$H/$SHARE/images/$IMG_AMD" ] && [ ! -e "$H/$SHARE/images/$IMG_ARM" ]; echo $?)"
  XENV=(FD_LOADED="lanternfish/daemon:$V")
  newhome; inst good --try "$REPOS"
  check "[$SH] an image of the same name already loaded: said plainly" 0 "$rc" "$out" "already loaded.*not the archive"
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
  truth "[$SH] environment: the image went to the contract path, quickstart.sh saw LF_IMAGE unset" \
    "$([ -f "$H/$SHARE/images/$IMG_ARM" ] && [ ! -e "$TMP/xdg" ] && grep -qx 'lf_image unset' "$H/qs.log" && grep -qx "lf_image_dir $H/$SHARE/images" "$H/qs.log"; echo $?)"
  XENV=()
  newhome; printf 'insecure\n' >"$H/.curlrc"
  out="$(cd "$TMP/cwd" && env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" $SH "$TMP/s/good.sh" 2>&1 </dev/null)" && rc=0 || rc=$?
  check "[$SH] ~/.curlrc is ignored (an untrusted certificate stays refused)" 1 "$rc" "$out" "download failed"
  truth "[$SH] ~/.curlrc: nothing installed" "$([ ! -e "$H/.local" ]; echo $?)"

  # --- interrupted, then resumed ----------------------------------------------------------
  newhome
  set -m
  (cd "$TMP/cwd" && exec env -i HOME="$H" PATH="$TPATH" TMPDIR="$TMP/t" LC_ALL=C \
    CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" $SH "$TMP/s/slow.sh" --try "$REPOS" \
    >"$TMP/int.out" 2>&1 </dev/null) &
  n=$!
  set +m
  for _ in $(seq 1 150); do grep -q "^GET /slow/$IMG_ARM" "$SRVLOG" && break; sleep 0.1; done
  sleep 0.3
  kill -TERM -- "-$n" 2>/dev/null || kill -TERM "$n" 2>/dev/null || true
  wait "$n" && rc=0 || rc=$?
  : >"$SRVLOG.tmp"; grep -v "^GET /slow/" "$SRVLOG" >"$SRVLOG.tmp" || true; mv -f "$SRVLOG.tmp" "$SRVLOG"
  truth "[$SH] interrupted during the image download: it stopped (exit $rc)" "$([ "$rc" != 0 ]; echo $?)"
  truth "[$SH] interrupted: nothing installed, no temporary directory left" "$(nothing && [ -z "$(ls -A "$TMP/t")" ]; echo $?)"
  rm -f "$TMP/www/slow/$IMG_ARM.slow"
  inst slow --try "$REPOS"
  check "[$SH] after the interruption, a re-run completes" 0 "$rc" "$out" "up --repos"
  touch "$TMP/www/slow/$IMG_ARM.slow"
  # the quick start fails to start: files stay, the message says how to go on
  newhome; XENV=(FQ_UP_RC=3)
  inst good --try "$REPOS"
  check "[$SH] up fails: the files stay and the message says how to resume" 3 "$rc" "$out" "lanternfish-quickstart up --repos $REPOS"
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
      CURL_CA_BUNDLE="$TMP/ca/cert.pem" FD_LOG="$TMP/docker.log" $SH -s -- --try "$REPOS" 2>&1)" && rc=0 || rc=$?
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
PORT_PID=$!
for _ in $(seq 1 100); do [ -s "$TMP/busy.port" ] && break; sleep 0.1; done
BUSY="$(cat "$TMP/busy.port")"
[ -n "$BUSY" ] || { echo "install-test.sh: no busy port" >&2; exit 1; }

for SH in "${SHELLS[@]}"; do
  echo "== installer under $SH"
  suite
done

echo "install-test.sh: $CHECKS checks, $FAILS failed (shells: ${SHELLS[*]})"
[ "$FAILS" = 0 ]
