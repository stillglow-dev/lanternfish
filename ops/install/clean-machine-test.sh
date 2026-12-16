#!/usr/bin/env bash
# Tests of ops/install/clean-machine.sh itself, in its host mode without
# --try (no Docker): on fixture releases whose client is a small shell
# script, it must pass a good release and fail one whose lfrg reports
# another version, leaves a file in HOME that uninstall does not remove,
# edits an existing shell start-up file, leaves a directory in TMPDIR, or
# leaves an empty ~/.config/lanternfish (the quick start's own directory).
# A release with no MANIFEST.sig is refused unless --throwaway-key is
# given. Everything is local: throwaway keys and certificate, a server on
# 127.0.0.1, a temporary HOME.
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
# quick-start archive and the image archives as names only (the client
# path does not read them), and an unsigned MANIFEST.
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
for n in ("lanternfish-quickstart-%s.tar.gz" % ver, "lanternfish-daemon-%s-amd64.tar.gz" % ver,
          "lanternfish-daemon-%s-arm64.tar.gz" % ver):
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
run --release "$TMP/no-such" --throwaway-key host
check "no release directory: refused" 2 "$rc" "$out" "MANIFEST"

echo "clean-machine-test.sh: $CHECKS checks, $FAILS failed"
[ "$FAILS" = 0 ]
