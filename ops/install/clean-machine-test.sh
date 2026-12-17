#!/usr/bin/env bash
# Tests of ops/install/clean-machine.sh itself, in its host mode without
# --try (no Docker): on fixture releases whose client is a small shell
# script, it must pass a good release and fail one whose lfrg reports
# another version, leaves a file in HOME that uninstall does not remove,
# edits an existing shell start-up file, leaves a directory in TMPDIR, or
# leaves an empty ~/.config/lanternfish (the quick start's own directory).
# A release with no MANIFEST.sig is refused unless --throwaway-key is
# given. host --try is refused when docker cannot say whether the image is
# loaded. The steps' Docker comparison (docker_left, cut out of
# clean-machine-steps.sh) runs against a fake docker: the Debian base
# image the build pulled and the build cache are named and allowed,
# anything else fails. Everything is local: throwaway keys and
# certificate, a server on 127.0.0.1, a temporary HOME.
#
# Needs python3, openssl, /usr/bin/curl and /usr/bin/ssh-keygen.
set -uo pipefail
for v in $(compgen -e); do
  case "$v" in
    LF_*|LANTERNFISH_*|DOCKER_*|XDG_*|CURL_*|SSL_CERT_*|SSH_AUTH_SOCK|SSH_AGENT_PID|BASH_ENV|ENV|CDPATH|*_proxy|*_PROXY)
      unset "$v" 2>/dev/null || true ;;
  esac
done
export LC_ALL=C
ROOT="$(cd "$(dirname "$0")/../.." && pwd -P)"
CM="$ROOT/ops/install/clean-machine.sh"
for t in python3 openssl; do
  command -v "$t" >/dev/null 2>&1 || { echo "clean-machine-test.sh: needs $t" >&2; exit 1; }
done
for t in /usr/bin/curl /usr/bin/ssh-keygen; do
  [ -x "$t" ] || { echo "clean-machine-test.sh: needs $t" >&2; exit 1; }
done
[ "$(id -u)" != 0 ] || { echo "clean-machine-test.sh: run as a user other than root" >&2; exit 1; }
TMP="$(mktemp -d)" || exit 1
TMP="$(cd "$TMP" && pwd -P)"
trap 'chmod -R u+rwX "$TMP" 2>/dev/null; rm -rf "$TMP"' EXIT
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

# mkrel.py OUT VERSION LFRG: a release with the three client archives
# (bin/lfrg is the shell script LFRG, %V% replaced by the version), the
# quick-start archive as a name only (the client path does not read it),
# and an unsigned MANIFEST. No image archive: a release carries none.
cat >"$TMP/mkrel.py" <<'EOF'
import gzip, hashlib, io, os, sys, tarfile
out, ver, lfrg = sys.argv[1], sys.argv[2], sys.argv[3].replace("%V%", sys.argv[2]).encode()
os.makedirs(out)
def targz(path, top, files):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.GNU_FORMAT) as t:
        def add(n, data=None, mode=0o644):
            i = tarfile.TarInfo(n); i.mtime = 0; i.mode = mode
            if data is None:
                i.type = tarfile.DIRTYPE; i.mode = 0o755; t.addfile(i)
            else:
                i.size = len(data); t.addfile(i, io.BytesIO(data))
        add(top); add(top + "/bin")
        for n, (d, m) in sorted(files.items()):
            add(top + "/" + n, d, m)
    with open(path, "wb") as f, gzip.GzipFile(fileobj=f, mode="wb", mtime=0) as gz:
        gz.write(buf.getvalue())
names = []
for tg in ("aarch64-apple-darwin", "x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"):
    top = "lanternfish-client-%s-%s" % (ver, tg)
    targz(os.path.join(out, top + ".tar.gz"), top, {"bin/lfrg": (lfrg, 0o755), "LICENSE": (b"l\n", 0o644)})
    names.append(top + ".tar.gz")
for n in ("lanternfish-quickstart-%s.tar.gz" % ver,):
    with open(os.path.join(out, n), "wb") as f:
        f.write(n.encode())
    names.append(n)
with open(os.path.join(out, "MANIFEST"), "w") as m:
    m.write("lanternfish-release %s\n" % ver)
    for n in sorted(names):
        with open(os.path.join(out, n), "rb") as f:
            m.write("%s  %s\n" % (hashlib.sha256(f.read()).hexdigest(), n))
EOF
GOOD='#!/bin/sh
case "$1" in --version) echo "lfrg %V%" ;; *) exit 2 ;; esac'
OTHER='#!/bin/sh
echo "lfrg 9.9.9"'
LITTER='#!/bin/sh
mkdir -p "$HOME/.cache/lfrg-litter" && echo x >"$HOME/.cache/lfrg-litter/x"
echo "lfrg %V%"'
# Leftovers the check must see: an edit of an existing shell start-up
# file, a directory left in TMPDIR, an empty ~/.config/lanternfish.
EDITRC='#!/bin/sh
echo "export PATH=\$HOME/.local/bin:\$PATH" >>"$HOME/.profile"
echo "lfrg %V%"'
TMPLITTER='#!/bin/sh
mkdir -p "${TMPDIR:-/tmp}/lanternfish-install.left"
echo "lfrg %V%"'
EMPTYCFG='#!/bin/sh
mkdir -p "$HOME/.config/lanternfish"
echo "lfrg %V%"'
python3 -I "$TMP/mkrel.py" "$TMP/good" 0.4.0 "$GOOD"
python3 -I "$TMP/mkrel.py" "$TMP/editrc" 0.4.0 "$EDITRC"
python3 -I "$TMP/mkrel.py" "$TMP/tmplitter" 0.4.0 "$TMPLITTER"
python3 -I "$TMP/mkrel.py" "$TMP/emptycfg" 0.4.0 "$EMPTYCFG"
python3 -I "$TMP/mkrel.py" "$TMP/other" 0.4.0 "$OTHER"
python3 -I "$TMP/mkrel.py" "$TMP/litter" 0.4.0 "$LITTER"
run() { out="$(bash "$CM" "$@" 2>&1 </dev/null)"; rc=$?; }

run --release "$TMP/good" --throwaway-key host
check "host, client only: a good release passes" 0 "$rc" "$out" "0 failed"
check "host, client only: it says the signature was checked" 0 "$rc" "$out" "ok: signature on MANIFEST"
check "host, client only: lfrg --version is checked" 0 "$rc" "$out" "ok   lfrg --version is 0.4.0"
check "host, client only: the re-run is checked" 0 "$rc" "$out" "ok   client install again"
check "host, client only: uninstall is checked" 0 "$rc" "$out" "ok   uninstall"
check "host, client only: HOME is checked for leftovers" 0 "$rc" "$out" "ok   nothing left in HOME"
check "host, client only: TMPDIR is checked for leftovers" 0 "$rc" "$out" "ok   nothing left in TMPDIR"
check "host, client only: --try is said to be skipped" 0 "$rc" "$out" "not tested: --try"
run --release "$TMP/other" --throwaway-key host
check "host: an lfrg of another version fails" 1 "$rc" "$out" "FAIL lfrg --version is 0.4.0"
run --release "$TMP/litter" --throwaway-key host
check "host: a file left in HOME fails" 1 "$rc" "$out" "FAIL nothing left in HOME"
check "host: the leftover is named" 1 "$rc" "$out" "lfrg-litter"
run --release "$TMP/editrc" --throwaway-key host
check "host: an edit of ~/.profile fails" 1 "$rc" "$out" "FAIL nothing left in HOME"
check "host: the edited file is named" 1 "$rc" "$out" "^    \./\.profile  cksum"
run --release "$TMP/tmplitter" --throwaway-key host
check "host: a directory left in TMPDIR fails" 1 "$rc" "$out" "FAIL nothing left in TMPDIR"
check "host: the TMPDIR leftover is named" 1 "$rc" "$out" "lanternfish-install.left"
run --release "$TMP/emptycfg" --throwaway-key host
check "host: an empty ~/.config/lanternfish left fails" 1 "$rc" "$out" "FAIL nothing left in HOME"
check "host: the empty directory is named" 1 "$rc" "$out" "^    \./\.config/lanternfish\$"
run --release "$TMP/good" host
check "host: an unsigned release without --throwaway-key is refused" 2 "$rc" "$out" "MANIFEST.sig"
run --release "$TMP/good" --throwaway-key
check "no mode: refused" 2 "$rc" "$out" "host or container"
run --release "$TMP/good" --throwaway-key container plan9
check "container: an unknown distribution is refused" 2 "$rc" "$out" "debian or ubuntu"
run --release "$TMP/good" --throwaway-key host --buildx
check "host: --buildx (a container's builder) is refused" 2 "$rc" "$out" "--buildx is for container mode"
run --release "$TMP/good" --throwaway-key host --preload "$TMP/good/MANIFEST"
check "host: --preload (the nested engine's) is refused" 2 "$rc" "$out" "--preload is for container mode"
run --release "$TMP/good" --throwaway-key container debian --preload "$TMP/no-such.tar"
check "container: --preload of a missing file is refused" 2 "$rc" "$out" "--preload: no file"
run --release "$TMP/no-such" --throwaway-key host
check "no release directory: refused" 2 "$rc" "$out" "MANIFEST"

# host --try: an engine that cannot say whether the image is loaded is not
# taken for a clean one (its image could be removed at the end).
mkdir -p "$TMP/fakebin"
cat >"$TMP/fakebin/docker" <<'EOF'
#!/bin/sh
case "$1 $2" in
  "version "* | "version") echo 29.1.3 ;;
  "image inspect") echo "permission denied while trying to connect to the docker API at unix:///var/run/docker.sock" >&2; exit 1 ;;
  *) exit 0 ;;
esac
EOF
chmod 755 "$TMP/fakebin/docker"
out="$(PATH="$TMP/fakebin:$PATH" bash "$CM" --release "$TMP/good" --throwaway-key host --try 2>&1 </dev/null)"; rc=$?
check "host --try: docker image inspect failing other than with No such image is refused" 2 "$rc" "$out" "could not tell whether lanternfish/daemon:0.4.0 is loaded.*permission denied"
# As docker 29 does: an empty line on standard output, the answer on standard
# error. "No such image" is a clean engine: the run goes on to the next check.
cat >"$TMP/fakebin/docker" <<'EOF'
#!/bin/sh
case "$1 $2" in
  "version "* | "version") echo 29.1.3 ;;
  "image inspect") eval "ref=\${$#}"; echo; echo "Error response from daemon: No such image: $ref" >&2; exit 1 ;;
  "ps -a") echo "fake: no containers listed" >&2; exit 1 ;;
  *) exit 0 ;;
esac
EOF
out="$(PATH="$TMP/fakebin:$PATH" bash "$CM" --release "$TMP/good" --throwaway-key host --try 2>&1 </dev/null)"; rc=$?
check "host --try: No such image with an empty line on standard output is a clean engine (the next check runs)" 2 "$rc" "$out" "could not list Docker's containers"

# host --try: the temporary HOME has no docker configuration, so docker
# finds no CLI plugin there (Docker Desktop's docker looks for compose and
# buildx only in the configuration directory's cli-plugins): the caller's
# plugins are reached through a docker configuration of the test's own.
mkdir -p "$TMP/uhome/.docker/cli-plugins"; : >"$TMP/uhome/.docker/cli-plugins/docker-compose"
cat >"$TMP/fakebin/docker" <<EOF
#!/bin/sh
case "\$1 \$2" in
  "version "* | "version") echo 29.1.3 ;;
  "image inspect") eval "ref=\\\${\$#}"; echo "Error response from daemon: No such image: \$ref" >&2; exit 1 ;;
  "compose version")
    if [ -e "\${DOCKER_CONFIG:-\$HOME/.docker}/cli-plugins/docker-compose" ]; then echo found >>"$TMP/compose.seen"; echo "Docker Compose version v5.0.0";
    else echo missing >>"$TMP/compose.seen"; echo "docker: unknown command: docker compose" >&2; exit 1; fi ;;
  *) exit 0 ;;
esac
EOF
: >"$TMP/compose.seen"
out="$(HOME="$TMP/uhome" PATH="$TMP/fakebin:$PATH" bash "$CM" --release "$TMP/good" --throwaway-key host --try 2>&1 </dev/null)"; rc=$?
check "host --try: the installer's docker finds the caller's compose plugin from the temporary HOME" 0 0 "$(cat "$TMP/compose.seen")" "^found$"
check "host --try: ... and never misses it" 0 0 "$(grep -c missing "$TMP/compose.seen")" "^0$"

# The steps' Docker comparison at the end of a --try run.
STEPS="$ROOT/ops/install/clean-machine-steps.sh"
cat >"$TMP/fakebin/docker" <<'EOF'
#!/bin/sh
case "$1 $2" in
  "image inspect") eval "ref=\${$#}"; [ -n "${FAKE_BASE_ID:-}" ] || { echo; echo "Error response from daemon: No such image: $ref" >&2; exit 1; }
    case "$FAKE_BASE_ID" in sha256:*) echo "$FAKE_BASE_ID" ;; *) echo "$FAKE_BASE_ID" >&2; exit 1 ;; esac ;;
  "buildx version") [ -z "${FAKE_NO_BUILDX:-}" ] || { echo "docker: unknown command: docker buildx" >&2; exit 1; }; echo "github.com/docker/buildx v0.30.1" ;;
  "builder du") [ -z "${FAKE_NO_BUILDX:-}" ] || { echo "docker: unknown command: docker builder du" >&2; exit 1; }; printf 'ID  RECLAIMABLE  SIZE  LAST ACCESSED
x   true         42MB  now
Shared:  0B
Private: 42MB
Reclaimable: 42MB
Total:   42MB
' ;;
  *) exit 3 ;;
esac
EOF
BASE=debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
BID=sha256:bbbb000000000000000000000000000000000000000000000000000000000000
snap() { printf 'containers
c1
volumes
networks
n1
images
'; printf '%s
' "$@"; }
dleft() { # FAKE_BASE_ID, then the images before and after (space separated)
  local bid="$1" b="$2" a="$3"
  # shellcheck disable=SC2086
  snap $b >"$TMP/d.before"
  # shellcheck disable=SC2086
  snap $a >"$TMP/d.after"
  out="$(FAKE_NO_BUILDX="${NOBX:-}" FAKE_BASE_ID="$bid" PATH="$TMP/fakebin:/usr/bin:/bin" sh -c '
    eval "$(awk '"'"'/^docker_left\(\) \{$/ { p = 1 } p { print } p && /^}$/ { exit }'"'"' "$1")"
    command -v docker_left >/dev/null 2>&1 || { echo "no docker_left in clean-machine-steps.sh"; exit 9; }
    docker_left "$2" "$3" "$4"' dleft "$STEPS" "$TMP/d.before" "$TMP/d.after" "$BASE" 2>&1)"; rc=$?
}
dleft "$BID" "sha256:aaaa" "sha256:aaaa $BID"
check "steps, Docker: the base image the build pulled is allowed" 0 "$rc" "$out" "base image the build pulled stays.*$BASE ($BID)"
check "steps, Docker: and the build cache is named, with its size" 0 "$rc" "$out" "build cache stays: 42MB in all"
dleft "$BID" "sha256:aaaa" "sha256:aaaa $BID sha256:cccc"
check "steps, Docker: another image left fails, and is named" 1 "$rc" "$out" "^> sha256:cccc"
dleft "$BID" "sha256:aaaa $BID" "sha256:aaaa $BID"
check "steps, Docker: a base image there at the start: nothing to name" 0 "$rc" "$out" "build cache"
check "steps, Docker: ... and not called pulled" 0 "$rc" "$(grep -c 'base image the build pulled' <<<"$out")" "^0\$"
dleft "" "sha256:aaaa" "sha256:aaaa sha256:dddd"
check "steps, Docker: an image left that is not the base fails" 1 "$rc" "$out" "^> sha256:dddd"
dleft "$BID" "sha256:aaaa $BID" "sha256:aaaa"
check "steps, Docker: an image removed fails too" 1 "$rc" "$out" "^< $BID"
NOBX=1 dleft "$BID" "sha256:aaaa" "sha256:aaaa $BID"
check "steps, Docker: no buildx (the classic builder): no build cache to name, said so" 0 "$rc" "$out" "no buildx: the classic builder"
NOBX=1 dleft "$BID" "sha256:aaaa" "sha256:aaaa $BID sha256:eeee"
check "steps, Docker: no buildx: an intermediate image left still fails" 1 "$rc" "$out" "^> sha256:eeee"
dleft "permission denied" "sha256:aaaa" "sha256:aaaa"
check "steps, Docker: a base-image check that fails other than with No such image fails" 1 "$rc" "$out" "could not tell whether the base image"

# The steps' HOME comparison: Docker's own files in ~/.docker, allowed by
# name, and only when --try built with buildx.
printf 'lanternfish-install: builder:      buildx, the engine'"'"'s own builder (default, driver docker)\nlanternfish-install: building      lanternfish/daemon:0.4.0 for linux/arm64\n' >"$TMP/bx.log"
printf 'lanternfish-install: builder:      the classic builder (docker build): buildx is not installed\nlanternfish-install: building      lanternfish/daemon:0.4.0 for linux/arm64\n' >"$TMP/classic.log"
printf 'lanternfish-install: builder:      buildx, the engine'"'"'s own builder (default, driver docker)\nlanternfish-install: note: lanternfish/daemon:0.4.0 is already in this Docker engine\n' >"$TMP/nobuild.log"
own() { # LOG ENTRY
  out="$(sh -c '
    eval "$(awk '"'"'/^docker_own\(\) \{$/ { p = 1 } p { print } p && /^}$/ { exit }'"'"' "$1")"
    command -v docker_own >/dev/null 2>&1 || { echo "no docker_own in clean-machine-steps.sh"; exit 9; }
    docker_own "$2" "$3"' own "$STEPS" "$1" "$2" 2>&1)"; rc=$?
}
own "$TMP/bx.log" "./.docker/.token_seed  cksum 123-36"
check "steps, HOME: a buildx build: ~/.docker/.token_seed is Docker's own" 0 "$rc" "$out" ""
own "$TMP/bx.log" "./.docker/.token_seed.lock  cksum 0-0"
check "steps, HOME: ... and its .lock" 0 "$rc" "$out" ""
own "$TMP/bx.log" "./.docker"
check "steps, HOME: ... and the ~/.docker directory" 0 "$rc" "$out" ""
own "$TMP/bx.log" "./.docker  cksum 1-1"
check "steps, HOME: a file named ~/.docker is not" 1 "$rc" "$out" ""
own "$TMP/bx.log" "./.docker/buildx"
check "steps, HOME: buildx's state (~/.docker/buildx) is not allowed" 1 "$rc" "$out" ""
own "$TMP/bx.log" "./.docker/config.json  cksum 1-2"
check "steps, HOME: another file in ~/.docker is not allowed" 1 "$rc" "$out" ""
own "$TMP/classic.log" "./.docker/.token_seed  cksum 123-36"
check "steps, HOME: the classic builder: the token seed is not allowed" 1 "$rc" "$out" ""
own "$TMP/nobuild.log" "./.docker/.token_seed  cksum 123-36"
check "steps, HOME: no build ran: the token seed is not allowed" 1 "$rc" "$out" ""

# Docker Desktop's docker makes ~/Library/Containers/com.docker.docker/Data
# in any HOME it runs under (macOS only): allowed by name, as directories.
dd() { # ENTRY
  out="$(HOME="$TMP/ddhome" sh -c '
    eval "$(awk '"'"'/^docker_desktop_own\(\) \{$/ { p = 1 } p { print } p && /^}$/ { exit }'"'"' "$1")"
    command -v docker_desktop_own >/dev/null 2>&1 || { echo "no docker_desktop_own in clean-machine-steps.sh"; exit 9; }
    docker_desktop_own "$2"' dd "$STEPS" "$1" 2>&1)"; rc=$?
}
mkdir -p "$TMP/ddhome/Library/Containers/com.docker.docker/Data/x"
if [ "$(uname -s)" = Darwin ]; then w=0; else w=1; fi
dd ./Library/Containers/com.docker.docker/Data
check "steps, HOME: Docker Desktop's Data directory is its own (on macOS)" "$w" "$rc" "$out" ""
dd ./Library
check "steps, HOME: ... and ~/Library that holds it (on macOS)" "$w" "$rc" "$out" ""
dd ./Library/Containers/com.docker.docker/Data/x
check "steps, HOME: something inside it is not allowed" 1 "$rc" "$out" ""
dd ./Library/Preferences
check "steps, HOME: another directory in ~/Library is not allowed" 1 "$rc" "$out" ""

echo "clean-machine-test.sh: $CHECKS checks, $FAILS failed"
[ "$FAILS" = 0 ]
