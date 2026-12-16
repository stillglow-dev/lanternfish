#!/usr/bin/env bash
# Tests of scripts/release-image-sources.sh (ops/release/image-sources.py)
# on crafted image archives and a crafted snapshot cache: no docker, no
# network (collect runs --offline; anything not in the cache is a
# refusal, so a test that would fetch fails instead).
set -uo pipefail
for v in $(compgen -e); do
  case "$v" in
    LF_*|LANTERNFISH_*|BASH_ENV|ENV|CDPATH|*_proxy|*_PROXY) unset "$v" 2>/dev/null ;;
  esac
done
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
RIS="$ROOT/scripts/release-image-sources.sh"
TMP="$(mktemp -d)" || exit 1
[ -d "$TMP" ] || exit 1
TMP="$(cd "$TMP" && pwd -P)"
trap 'rm -rf "$TMP"' EXIT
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
lacks() { # name, text, pattern it must not hold
  CHECKS=$((CHECKS + 1))
  if grep -q -- "$3" <<<"$2"; then
    echo "FAIL $1: found '$3'"; FAILS=$((FAILS + 1))
  else
    echo "ok   $1"
  fi
}

# mk.py image OUT ARCH SPEC: an image archive whose layers are SPEC (JSON:
# a list of layers, each a list of [path, kind, content]; kind file, dir,
# sym). mk.py cache DIR SPEC: a snapshot cache (the keys image-sources.py
# uses) for SPEC: {"src version": {file: content}}; the .dsc is written
# with the right Checksums-Sha256 unless "dsc" is given. mk.py tamper DIR
# SHA1: change a cached file's bytes.
cat >"$TMP/mk.py" <<'EOF'
import gzip, hashlib, io, json, os, sys, tarfile, urllib.parse
def add(t, name, data=None, kind="file", target=""):
    i = tarfile.TarInfo(name)
    if kind == "dir": i.type = tarfile.DIRTYPE
    elif kind == "sym": i.type = tarfile.SYMTYPE; i.linkname = target
    else: i.size = len(data)
    t.addfile(i, io.BytesIO(data) if kind == "file" else None)
if sys.argv[1] == "image":
    out, arch, spec = sys.argv[2], sys.argv[3], json.loads(sys.argv[4])
    with gzip.GzipFile(out, "wb", mtime=0) as gz, tarfile.open(fileobj=gz, mode="w") as t:
        cfg = json.dumps({"os": "linux", "architecture": arch}).encode()
        add(t, "blobs/cfg", cfg)
        layers = []
        for n, entries in enumerate(spec):
            b = io.BytesIO()
            with tarfile.open(fileobj=b, mode="w") as lt:
                for name, kind, arg in entries:
                    add(lt, name, arg.encode(), kind, arg)
            add(t, "blobs/l%d" % n, b.getvalue())
            layers.append("blobs/l%d" % n)
        add(t, "manifest.json", json.dumps([{"Config": "blobs/cfg", "RepoTags": ["lanternfish/daemon:9.9.9"], "Layers": layers}]).encode())
elif sys.argv[1] == "cache":
    d, spec = sys.argv[2], json.loads(sys.argv[3])
    os.makedirs(d, exist_ok=True)
    for key, files in spec.items():
        src, ver = key.split(" ")
        files = {n: c.encode() for n, c in files.items()}
        dscname = "%s_%s.dsc" % (src, ver.split(":")[-1])
        if dscname not in files:
            lines = "".join(" %s %d %s\n" % (hashlib.sha256(c).hexdigest(), len(c), n) for n, c in sorted(files.items()))
            files[dscname] = ("Format: 3.0 (quilt)\nSource: %s\nVersion: %s\nChecksums-Sha256:\n%s" % (src, ver, lines)).encode()
        result, info = [], {}
        for n, c in files.items():
            h = hashlib.sha1(c).hexdigest()
            open(os.path.join(d, "file_" + h), "wb").write(c)
            if h not in info:
                result.append({"hash": h})
            info.setdefault(h, []).append({"name": n, "archive_name": "debian", "path": "/pool/main/x/" + src})
        q = urllib.parse.quote
        url = "https://snapshot.debian.org/mr/package/%s/%s/srcfiles?fileinfo=1" % (q(src, safe=""), q(ver, safe=""))
        open(os.path.join(d, "mr_" + hashlib.sha256(url.encode()).hexdigest()), "w").write(json.dumps({"result": result, "fileinfo": info}))
elif sys.argv[1] == "tamper":
    p = os.path.join(sys.argv[2], "file_" + sys.argv[3])
    open(p, "ab").write(b"x")
EOF
mk() { python3 -I "$TMP/mk.py" "$@"; }

STATUS1='Package: libfoo1\nStatus: install ok installed\nArchitecture: amd64\nVersion: 1.2-3+b1\nSource: foo (1.2-3)\nDescription: x\n continued\n\nPackage: git\nStatus: install ok installed\nArchitecture: amd64\nVersion: 1:2.47.3-0+deb13u1\n\nPackage: tini\nStatus: install ok installed\nArchitecture: amd64\nVersion: 0.19.0-3\nBuilt-Using: glibc (= 2.41-12)\n'
STATUS2="$STATUS1"'\nPackage: libfoo-dev\nStatus: deinstall ok config-files\nArchitecture: amd64\nVersion: 1.2-3+b1\nSource: foo (1.2-3)\n'
s1="$(printf "$STATUS1")"; s2="$(printf "$STATUS2")"
js() { python3 -I -c 'import json, sys; print(json.dumps(sys.argv[1]))' "$1"; }
LAYERS="[[[\"var/lib/dpkg/status\",\"file\",$(js "$s1")],[\"usr/share/doc/git/copyright\",\"file\",\"GPL-2\"],[\"usr/share/doc/libfoo1\",\"sym\",\"foo-base\"],[\"usr/share/doc/foo-base/copyright\",\"file\",\"LGPL\"],[\"usr/share/doc/tini/copyright\",\"file\",\"MIT\"]],\
[[\"var/lib/dpkg/status\",\"file\",$(js "$s2")],[\"usr/share/doc/.wh.tini\",\"file\",\"\"],[\"usr/share/doc/.wh.libfoo1\",\"file\",\"\"]]]"
mk image "$TMP/img-amd64.tar.gz" amd64 "$LAYERS"

# --- list ----------------------------------------------------------------------
out="$(bash "$RIS" list "$TMP/img-amd64.tar.gz" 2>&1)"; rc=$?
check "list: reads the image's dpkg status" 0 "$rc" "$out" "^arch	package	version	source	source_version	licence\$"
check "list: a binNMU's source version is its Source field's" 0 0 "$out" "^amd64	libfoo1	1.2-3+b1	foo	1.2-3	"
check "list: a package with no Source is its own source, epoch kept" 0 0 "$out" "^amd64	git	1:2.47.3-0+deb13u1	git	1:2.47.3-0+deb13u1	/usr/share/doc/git/copyright\$"
check "list: Built-Using sources are listed" 0 0 "$out" "^amd64	built-using:tini	0.19.0-3	glibc	2.41-12	debian/copyright in the source"
check "list: a later layer's status is the one read" 0 0 "$out" "^amd64	libfoo-dev	"
check "list: a doc directory removed by a later layer: absent" 0 0 "$out" "^amd64	tini	0.19.0-3	tini	0.19.0-3	absent\$"
check "list: a removed link, a package of the same source has one" 0 0 "$out" "^amd64	libfoo1	1.2-3+b1	foo	1.2-3	absent\$"

# --- collect -----------------------------------------------------------------
CACHE="$TMP/cache"
SPEC='{"foo 1.2-3": {"foo_1.2.orig.tar.gz": "orig", "foo_1.2-3.debian.tar.xz": "deb"},
 "git 1:2.47.3-0+deb13u1": {"git_2.47.3.orig.tar.xz": "gitsrc", "git_2.47.3-0+deb13u1.debian.tar.xz": "gitdeb"},
 "tini 0.19.0-3": {"tini_0.19.0.orig.tar.gz": "t", "tini_0.19.0-3.debian.tar.xz": "td"},
 "glibc 2.41-12": {"glibc_2.41.orig.tar.xz": "libc", "glibc_2.41-12.debian.tar.xz": "libcd"}}'
mk cache "$CACHE" "$SPEC"
col() { # OUT-DIR [args]
  local o="$1"; shift
  rm -rf "$o"; mkdir -p "$o"
  out="$(bash "$RIS" collect --version 9.9.9 --out "$o" --cache "$CACHE" --offline --epoch 1765000000 "$@" "$TMP/img-amd64.tar.gz" 2>&1)"; rc=$?
}
A="lanternfish-image-sources-9.9.9.tar"
col "$TMP/o1"
check "collect: every source found and checked" 0 "$rc" "$out" "$A: [0-9]* bytes, sha256 [0-9a-f]\{64\}, 5 package lines, 4 source packages, 12 files"
check "collect: a package with no copyright file is named" 0 0 "$out" "note: amd64 tini: no copyright file in the image"
list="$(tar -tf "$TMP/o1/$A" 2>&1)"
check "collect: one top directory, the README, the lists" 0 0 "$list" "^lanternfish-image-sources-9.9.9/SOURCES.tsv\$"
check "collect: each source under <source>_<version> (no epoch in the name)" 0 0 "$list" "^lanternfish-image-sources-9.9.9/git_2.47.3-0+deb13u1/git_2.47.3-0+deb13u1.dsc\$"
check "collect: the Built-Using source too" 0 0 "$list" "^lanternfish-image-sources-9.9.9/glibc_2.41-12/glibc_2.41.orig.tar.xz\$"
lacks "collect: nothing outside the top directory" "$list" "^[^l]"
srcs="$(tar -xOf "$TMP/o1/$A" lanternfish-image-sources-9.9.9/SOURCES.tsv)"
check "collect: SOURCES.tsv pins each file by sha256 and sha1" 0 0 "$srcs" "^foo	1.2-3	foo_1.2.orig.tar.gz	4	$(printf orig | shasum -a 256 | cut -c1-64)	$(printf orig | shasum -a 1 | cut -c1-40)	https://snapshot.debian.org/file/"
col "$TMP/o2"
check "collect: the same inputs give the same bytes" 0 0 "$(cmp "$TMP/o1/$A" "$TMP/o2/$A" && echo same)" "^same\$"
owner="$(python3 -I -c 'import sys, tarfile; t = tarfile.open(sys.argv[1]); print(sorted({(m.uid, m.gid, m.mtime) for m in t}))' "$TMP/o1/$A")"
check "collect: owner 0 and the given mtime on every member" 0 0 "$owner" "^\[(0, 0, 1765000000)\]\$"

# One content known under two names (snapshot.debian.org lists it once):
# each name the .dsc names is in the asset.
rm -rf "$CACHE"; mk cache "$CACHE" "$(python3 -I -c 'import json, sys; d = json.loads(sys.argv[1]); d["foo 1.2-3"]["foo_1.2.orig-docs.tar.gz"] = "orig"; print(json.dumps(d))' "$SPEC")"
col "$TMP/o2"
check "collect: one content under two names: both names taken" 0 "$rc" "$(tar -tf "$TMP/o2/$A" 2>&1)" "foo_1.2-3/foo_1.2.orig-docs.tar.gz"
rm -rf "$CACHE"; mk cache "$CACHE" "$SPEC"

# Fails closed, and writes nothing.
refused() { # NAME PATTERN: collect refused, and no asset in the output
  check "collect refuses: $1" 1 "$rc" "$out" "REFUSED: .*$2"
  check "collect refuses: $1: nothing written" 0 0 "$(ls -A "$TMP/o3" | tr '\n' ' ')x" "^x\$"
}
rm -rf "$CACHE"; mk cache "$CACHE" "$(python3 -I -c 'import json, sys; d = json.loads(sys.argv[1]); del d["glibc 2.41-12"]; print(json.dumps(d))' "$SPEC")"
col "$TMP/o3"; refused "a source not in the snapshot" "offline, and not in the cache: https://snapshot.debian.org/mr/package/glibc/2.41-12/"
rm -rf "$CACHE"; mk cache "$CACHE" "$SPEC"
mk tamper "$CACHE" "$(printf libc | shasum -a 1 | cut -c1-40)"
col "$TMP/o3"; refused "a file that does not match its sha1" "glibc 2.41-12: glibc_2.41.orig.tar.xz does not match its sha1"
rm -rf "$CACHE"; mk cache "$CACHE" "$(python3 -I -c 'import json, sys; d = json.loads(sys.argv[1]); d["tini 0.19.0-3"]["tini_0.19.0-3.dsc"] = "Checksums-Sha256:\n " + "0" * 64 + " 1 tini_0.19.0.orig.tar.gz\n " + "0" * 64 + " 2 tini_0.19.0-3.debian.tar.xz\n"; print(json.dumps(d))' "$SPEC")"
col "$TMP/o3"; refused "a file that does not match its .dsc" "tini 0.19.0-3: tini_0.19.0.*does not match its .dsc"
rm -rf "$CACHE"; mk cache "$CACHE" "$(python3 -I -c 'import hashlib, json, sys; d = json.loads(sys.argv[1]); f = d["tini 0.19.0-3"]; f["tini_0.19.0-3.dsc"] = "Checksums-Sha256:\n" + "".join(" %s %d %s\n" % (hashlib.sha256(c.encode()).hexdigest(), len(c), n) for n, c in sorted(f.items())) + " " + "1" * 64 + " 3 tini_0.19.0-3.missing.tar.xz\n"; print(json.dumps(d))' "$SPEC")"
col "$TMP/o3"; refused "a .dsc naming a file the snapshot does not list" "the .dsc names tini_0.19.0-3.missing.tar.xz, which the snapshot does not list"
rm -rf "$CACHE"; mk cache "$CACHE" "$(python3 -I -c 'import hashlib, json, sys; d = json.loads(sys.argv[1]); f = d["tini 0.19.0-3"]; f["tini_0.19.0-3.dsc"] = "Checksums-Sha256:\n" + "".join(" %s %d %s\n" % (hashlib.sha256(c.encode()).hexdigest(), len(c), n) for n, c in sorted(f.items())); f["tini_0.19.0.git.tar.xz"] = "other"; print(json.dumps(d))' "$SPEC")"
col "$TMP/o2"
check "collect: a file the snapshot lists but the .dsc does not name is skipped, said so" 0 "$rc" "$out" "note: tini 0.19.0-3: the snapshot also lists tini_0.19.0.git.tar.xz, which the .dsc does not name; skipped"
lacks "collect: ... and not in the asset" "$(tar -tf "$TMP/o2/$A")" "git.tar.xz"
rm -rf "$CACHE"; mk cache "$CACHE" "$SPEC"
mk image "$TMP/bad.tar.gz" amd64 '[[["usr/share/doc/git/copyright","file","x"]]]'
out="$(bash "$RIS" list "$TMP/bad.tar.gz" 2>&1)"; rc=$?
check "list refuses: an image with no dpkg status" 1 "$rc" "$out" "no dpkg status in the image"
mk image "$TMP/bad.tar.gz" amd64 '[[["var/lib/dpkg/status","file","Package: ../x\nVersion: 1\n"]]]'
out="$(bash "$RIS" list "$TMP/bad.tar.gz" 2>&1)"; rc=$?
check "list refuses: a package name that is not a Debian name" 1 "$rc" "$out" "is not a Debian package"
out="$(bash "$RIS" collect --version 1.0 --out "$TMP/o3" "$TMP/img-amd64.tar.gz" 2>&1)"; rc=$?
check "collect refuses: a version that is not a release version" 1 "$rc" "$out" "not a release version"

echo "release-image-sources-test.sh: $CHECKS checks, $FAILS failed"
[ "$FAILS" = 0 ]
