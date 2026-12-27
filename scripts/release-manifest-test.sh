#!/usr/bin/env bash
# Tests of scripts/release-manifest.sh (assemble, verify) and
# scripts/release-sign.sh (R127), on fixture release outputs: no docker,
# no cargo, no network, no real key. The sign step runs the real
# ssh-keygen with throwaway keys made in a temp directory and removed with
# it (signing with the release key is done by the release maintainer).
#
# The MANIFEST format: line 1
# `lanternfish-release <version>`, then `<sha256>  <name>` lines only. The
# test also runs the installer's own parse (ops/install/
# install.sh.in, its lf_lookup) and the operator's `shasum -c` line on
# the result.
set -uo pipefail
for v in $(compgen -e); do
  case "$v" in
    LF_*|LANTERNFISH_*|GIT_*|BASH_ENV|ENV|CDPATH|SSH_AUTH_SOCK) unset "$v" 2>/dev/null ;;
  esac
done
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
RM="$ROOT/scripts/release-manifest.sh"
RS="$ROOT/scripts/release-sign.sh"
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
truth() { # name, condition result (0 = ok)
  CHECKS=$((CHECKS + 1))
  if [ "$2" = 0 ]; then echo "ok   $1"; else echo "FAIL $1"; FAILS=$((FAILS + 1)); fi
}

V=0.1.0
C=0123456789abcdef0123456789abcdef01234567
sha() { shasum -a 256 "$1" | cut -d' ' -f1; }
size() { wc -c <"$1" | tr -d ' '; }

# mkimg.py OUT NAME ARCH ELF: an image archive as release.sh writes it
# (docker save of one image, renamed, gzip): manifest.json, index.json
# and blobs named by digest; its config says linux/ARCH and its layer
# holds a daemon binary whose ELF machine is ELF.
cat >"$TMP/mkimg.py" <<'EOF'
import gzip, hashlib, io, json, sys, tarfile
out, name, arch, elf = sys.argv[1:5]
ELF = {"amd64": b"\x7fELF\x02\x01\x01" + b"\0" * 9 + b"\x02\x00\x3e\x00" + b"\0" * 44,
       "arm64": b"\x7fELF\x02\x01\x01" + b"\0" * 9 + b"\x02\x00\xb7\x00" + b"\0" * 44}
blobs = {}
def blob(d):
    h = hashlib.sha256(d).hexdigest(); blobs[h] = d; return h
lb = io.BytesIO()
with tarfile.open(fileobj=lb, mode="w") as lt:
    i = tarfile.TarInfo("usr/local/bin/lanternfish-daemon"); i.size = len(ELF[elf]); i.mode = 0o755
    lt.addfile(i, io.BytesIO(ELF[elf]))
layer = blob(lb.getvalue())
cfg = blob(json.dumps({"architecture": arch, "os": "linux"}).encode())
man = blob(json.dumps({"schemaVersion": 2, "config": {"digest": "sha256:" + cfg}, "layers": [{"digest": "sha256:" + layer}]}).encode())
index = {"schemaVersion": 2, "manifests": [{"digest": "sha256:" + man, "annotations": {
    "io.containerd.image.name": "docker.io/" + name, "org.opencontainers.image.ref.name": name.rsplit(":", 1)[1]}}]}
with gzip.GzipFile(out, "wb", mtime=0) as gz, tarfile.open(fileobj=gz, mode="w") as t:
    def add(n, d):
        i = tarfile.TarInfo(n); i.size = len(d); t.addfile(i, io.BytesIO(d))
    for h in sorted(blobs):
        add("blobs/sha256/" + h, blobs[h])
    add("index.json", json.dumps(index).encode())
    add("manifest.json", json.dumps([{"Config": "blobs/sha256/" + cfg, "RepoTags": [name], "Layers": ["blobs/sha256/" + layer]}]).encode())
EOF
# mkqs VERSION OUT [EPOCH] [variant]: a quick-start archive as
# quickstart-archive.sh lays it out (staged by it; tarred here, since the
# release's GNU tar may be absent). variant: unstamped, extra, mode.
mkqs() {
  local v="$1" out="$2" e="${3:-1765000000}" var="${4:-}" d
  d="$(mktemp -d "$TMP/qs.XXXXXX")"
  bash "$ROOT/ops/release/quickstart-archive.sh" --stage "$ROOT" "$d" "$v" || return 1
  case "$var" in
    unstamped) sed -i.b 's/^LF_VERSION_DEFAULT=.*/LF_VERSION_DEFAULT="@LF_VERSION@"/' "$d/lanternfish-quickstart-$v/quickstart.sh"; rm -f "$d/lanternfish-quickstart-$v/quickstart.sh.b" ;;
    extra) echo x >"$d/lanternfish-quickstart-$v/smoke.sh"; chmod 0644 "$d/lanternfish-quickstart-$v/smoke.sh" ;;
    mode) chmod 0644 "$d/lanternfish-quickstart-$v/quickstart.sh" ;;
  esac
  python3 -I - "$d" "lanternfish-quickstart-$v" "$e" "$out" <<'EOF'
import gzip, os, sys, tarfile
parent, name, epoch, out = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]
with gzip.GzipFile(out, "wb", mtime=0) as gz, tarfile.open(fileobj=gz, mode="w", format=tarfile.GNU_FORMAT) as t:
    for p in [name] + sorted(os.path.join(name, f) for f in os.listdir(os.path.join(parent, name))):
        i = t.gettarinfo(os.path.join(parent, p), p)
        i.mtime, i.uid, i.gid, i.uname, i.gname = epoch, 0, 0, "", ""
        if i.isdir():
            t.addfile(i)
        else:
            with open(os.path.join(parent, p), "rb") as f:
                t.addfile(i, f)
EOF
  rm -rf "$d"
}
QS_GOOD="$TMP/qs-good.tar.gz"
mkqs "$V" "$QS_GOOD" || { echo "release-manifest-test.sh: ABORT: no quick-start fixture"; exit 2; }
# image OUT-DIR ARCH [NAME] [CONFIG-ARCH] [ELF]: an image archive and its IMAGE-SHA256SUMS
image() {
  local d="$1" a="$2" f="$1/lanternfish-daemon-$V-$2.tar.gz"
  python3 -I "$TMP/mkimg.py" "$f" "${3:-lanternfish/daemon:$V}" "${4:-$a}" "${5:-$a}"
  (cd "$d" && shasum -a 256 "lanternfish-daemon-$V-$a.tar.gz" >IMAGE-SHA256SUMS)
}

# linux OUT TARGET ARCH [VERSION] [COMMIT]: a release.sh output for one
# Linux target, with the server tarball, the client tarball (static musl,
# its own triple), the quick-start archive (the same bytes from every
# Linux build: QS_GOOD), the loose binaries, SHA256SUMS and BUILDINFO.json
# (files, the server binaries' glibc floors, lfrg's static target, the
# quick-start archive's record).
linux() {
  local d="$1" t="$2" a="$3" v="${4:-$V}" c="${5:-$C}"
  local m="${2%-gnu}-musl" q="lanternfish-quickstart-${4:-$V}.tar.gz"
  mkdir -p "$d"
  echo "server $t $v" >"$d/lanternfish-$v-$t.tar.gz"
  echo "client $m $v" >"$d/lanternfish-client-$v-$m.tar.gz"
  if [ "$v" = "$V" ]; then cp "$QS_GOOD" "$d/$q"; else mkqs "$v" "$d/$q"; fi
  echo "daemon $a" >"$d/lanternfish-daemon"; echo "cli $a" >"$d/lanternfish"; echo "lfrg $a" >"$d/lfrg"
  (cd "$d" && shasum -a 256 "lanternfish-$v-$t.tar.gz" "lanternfish-client-$v-$m.tar.gz" "$q" \
    lanternfish-daemon lanternfish lfrg >SHA256SUMS)
  cat >"$d/BUILDINFO.json" <<JSON
{
  "version": "$v",
  "commit": "$c",
  "source_date_epoch": 1765000000,
  "target": "$t",
  "toolchain": "rustc 1.100.1",
  "builder": "rust:1.100.1-slim-trixie@sha256:x",
  "cargo_lock_sha256": "00",
  "profile": "dist",
  "glibc_floor": {"lanternfish-daemon": "2.34", "lanternfish": "2.34"},
  "static": {"lfrg": "$m"},
  "files": [
    {"name": "lanternfish-$v-$t.tar.gz", "size": $(size "$d/lanternfish-$v-$t.tar.gz"), "sha256": "$(sha "$d/lanternfish-$v-$t.tar.gz")"},
    {"name": "lanternfish-client-$v-$m.tar.gz", "size": $(size "$d/lanternfish-client-$v-$m.tar.gz"), "sha256": "$(sha "$d/lanternfish-client-$v-$m.tar.gz")"}
  ],
  "quickstart": {"name": "$q", "size": $(size "$d/$q"), "sha256": "$(sha "$d/$q")"}
}
JSON
}
# darwin OUT: the darwin-arm64 client output (no server tarball, no glibc).
darwin() {
  local d="$1" t=aarch64-apple-darwin
  mkdir -p "$d"
  echo "client $t $V" >"$d/lanternfish-client-$V-$t.tar.gz"
  echo "lfrg macho" >"$d/lfrg"
  (cd "$d" && shasum -a 256 "lanternfish-client-$V-$t.tar.gz" lfrg >SHA256SUMS)
  cat >"$d/BUILDINFO.json" <<JSON
{
  "version": "$V",
  "commit": "$C",
  "source_date_epoch": 1765000000,
  "target": "$t",
  "toolchain": "rustc 1.100.1",
  "builder": "native",
  "cargo_lock_sha256": "00",
  "profile": "dist",
  "macos_min": "11.0",
  "files": [
    {"name": "lanternfish-client-$V-$t.tar.gz", "size": $(size "$d/lanternfish-client-$V-$t.tar.gz"), "sha256": "$(sha "$d/lanternfish-client-$V-$t.tar.gz")"}
  ]
}
JSON
}
fresh() { # the three standard inputs under $TMP/in, each Linux one with its image
  rm -rf "$TMP/in" "$TMP/m"
  linux "$TMP/in/amd" x86_64-unknown-linux-gnu amd64
  image "$TMP/in/amd" amd64
  linux "$TMP/in/arm" aarch64-unknown-linux-gnu arm64
  image "$TMP/in/arm" arm64
  darwin "$TMP/in/mac"
}
noimg() { rm -f "$TMP/in/amd/lanternfish-daemon-$V-amd64.tar.gz" "$TMP/in/amd/IMAGE-SHA256SUMS" "$TMP/in/arm/lanternfish-daemon-$V-arm64.tar.gz" "$TMP/in/arm/IMAGE-SHA256SUMS"; }
asm() { out="$(bash "$RM" assemble --out "$TMP/m" "$@" 2>&1)"; rc=$?; }
ver() { out="$(bash "$RM" verify "$TMP/m" 2>&1)"; rc=$?; }

# --- assemble and verify: the good case -------------------------------------
fresh
asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
check "assemble: three targets" 0 "$rc" "$out" "MANIFEST"
ver
check "verify: the assembled directory passes" 0 "$rc" "$out" "ok"
truth "MANIFEST line 1 names the version" "$([ "$(sed -n 1p "$TMP/m/MANIFEST" 2>/dev/null)" = "lanternfish-release $V" ]; echo $?)"
bad="$(sed 1d "$TMP/m/MANIFEST" 2>/dev/null | grep -cvE '^[0-9a-f]{64}  [A-Za-z0-9._+-]+$')"
truth "MANIFEST: every other line is <sha256>  <name>" "$([ "$bad" = 0 ] && [ -s "$TMP/m/MANIFEST" ]; echo $?)"
for n in "lanternfish-client-$V-aarch64-apple-darwin.tar.gz" "lanternfish-client-$V-x86_64-unknown-linux-musl.tar.gz" \
  "lanternfish-client-$V-aarch64-unknown-linux-musl.tar.gz" "lanternfish-$V-x86_64-unknown-linux-gnu.tar.gz" \
  "lanternfish-daemon-$V-amd64.tar.gz" "BUILDINFO-aarch64-apple-darwin.json" "BUILDINFO-x86_64-unknown-linux-gnu.json"; do
  truth "MANIFEST lists $n" "$(grep -qE "^[0-9a-f]{64}  ${n//./\\.}\$" "$TMP/m/MANIFEST" 2>/dev/null; echo $?)"
done
truth "MANIFEST lists no loose binary" "$(! grep -qE '  (lfrg|lanternfish|lanternfish-daemon|SHA256SUMS|BUILDINFO\.json)$' "$TMP/m/MANIFEST" 2>/dev/null; echo $?)"
# The installer template (install.sh.in) end to end over the assembled
# MANIFEST: its own lf_detect_target (uname stubbed), its own archive name
# line and its own lf_lookup, read out of the template, not copied here. The
# fixture names follow build-inner.sh's (checked below), so the name the
# installer asks for is the name the build writes.
INST="$ROOT/ops/install/install.sh.in"
inst_lookup() { # uname -s, uname -m: prints "<archive> <hash>" as the installer takes them
  local os="$1" arch="$2"
  (
    eval "$(sed '$d' "$INST")" || exit 9
    uname() { case "$1" in -s) echo "$os" ;; -m) echo "$arch" ;; *) exit 9 ;; esac; }
    sysctl() { echo 0; }
    lf_die() { echo "lf_die: $*"; exit 8; }
    LF_VERSION=$V lf_tmp="$TMP/m"
    lf_detect_target
    eval "$(grep -E '^  lf_archive=' "$INST")"
    lf_lookup "$lf_archive"
    echo "$lf_archive $lf_want"
  ) 2>&1
}
for h in "Linux x86_64 amd" "Linux amd64 amd" "Linux aarch64 arm" "Darwin arm64 mac"; do
  set -- $h
  got="$(inst_lookup "$1" "$2")"
  a="${got%% *}"
  truth "the installer on $1 $2 finds its archive's hash in the MANIFEST ($got)" \
    "$([ -n "$a" ] && [ -f "$TMP/in/$3/$a" ] && [ "$got" = "$a $(sha "$TMP/in/$3/$a")" ]; echo $?)"
done
truth "the installer reaches every client archive the MANIFEST lists" \
  "$([ "$(grep -c '  lanternfish-client-' "$TMP/m/MANIFEST")" = 3 ]; echo $?)"
truth "build-inner.sh names the Linux client archive as the fixtures do" \
  "$(grep -qF 'CTARGET="${TARGET%-gnu}-musl"' "$ROOT/ops/release/build-inner.sh" &&
    grep -qF 'CNAME="lanternfish-client-${LF_VERSION}-${CTARGET}"' "$ROOT/ops/release/build-inner.sh"; echo $?)"
out="$(cd "$TMP/m" 2>/dev/null && sed 1d MANIFEST | shasum -a 256 -c 2>&1)"; rc=$?
check "the operator's sed 1d | shasum -c passes" 0 "$rc" "$out" "OK"
# The sizes and the glibc floor travel in BUILDINFO-<target>.json.
truth "BUILDINFO-x86_64 keeps the glibc floor and lfrg's static target" "$(grep -q '"lanternfish-daemon": "2.34"' "$TMP/m/BUILDINFO-x86_64-unknown-linux-gnu.json" && grep -q '"lfrg": "x86_64-unknown-linux-musl"' "$TMP/m/BUILDINFO-x86_64-unknown-linux-gnu.json" 2>/dev/null; echo $?)"
# A fragment (one target's assembled directory) is an input too.
mkdir -p "$TMP/frag"; rm -rf "$TMP/m"
asm "$TMP/in/amd"; mv "$TMP/m" "$TMP/frag/amd"
asm "$TMP/frag/amd" "$TMP/in/mac"
check "assemble: a fragment plus a release output" 0 "$rc" "$out" "MANIFEST"
ver
check "verify: fragment-assembled directory passes" 0 "$rc" "$out" "ok"

# --- verify refuses ---------------------------------------------------------
mutate() { # name, command run in $TMP/m, pattern
  fresh; asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
  (cd "$TMP/m" && eval "$2") >/dev/null 2>&1
  ver
  check "verify refuses: $1" 1 "$rc" "$out" "$3"
}
mutate "a changed archive" "echo x >>lanternfish-client-$V-x86_64-unknown-linux-musl.tar.gz" "sha256"
mutate "a missing archive" "rm lanternfish-client-$V-aarch64-apple-darwin.tar.gz" "missing"
mutate "an unlisted file" "echo extra >lanternfish-client-$V-riscv64gc-unknown-linux-gnu.tar.gz" "not listed"
mutate "a hidden unlisted file" "echo extra >.hidden" "not listed"
mutate "a link in place of an archive" "mv lanternfish-$V-aarch64-unknown-linux-gnu.tar.gz x && ln -s x lanternfish-$V-aarch64-unknown-linux-gnu.tar.gz" "link\|not listed"
mutate "a wrong version line" "sed -i.b '1s/.*/lanternfish-release 0.0.9/' MANIFEST && rm MANIFEST.b" "version"
mutate "a dirty version line" "sed -i.b '1s/.*/lanternfish-release $V-dirty/' MANIFEST && rm MANIFEST.b" "version"
mutate "a malformed line" "printf 'zz  lanternfish-$V-aarch64-unknown-linux-gnu.tar.gz\n' >>MANIFEST" "line"
mutate "a duplicate name" "tail -1 MANIFEST >>MANIFEST" "twice"
mutate "a path in a name" "printf '%064d  ../x\n' 0 >>MANIFEST" "line"
mutate "a name of another version" "echo y >lanternfish-client-0.0.9-x86_64-unknown-linux-musl.tar.gz && printf '%s  %s\n' \$(shasum -a 256 lanternfish-client-0.0.9-x86_64-unknown-linux-musl.tar.gz) >>MANIFEST" "name"
mutate "a missing glibc floor" "python3 -I -c 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); del d[\"glibc_floor\"][\"lanternfish-daemon\"]; json.dump(d,open(p,\"w\"))' BUILDINFO-aarch64-unknown-linux-gnu.json && sed -i.b '/BUILDINFO-aarch64-unknown-linux-gnu/d' MANIFEST && rm MANIFEST.b && printf '%s  %s\n' \$(shasum -a 256 BUILDINFO-aarch64-unknown-linux-gnu.json) >>MANIFEST" "glibc"
rebi() { # python edit of BUILDINFO $1, then its MANIFEST line rewritten
  echo "python3 -I -c '$2' BUILDINFO-$1.json && sed -i.b '/BUILDINFO-$1/d' MANIFEST && rm MANIFEST.b && printf '%s  %s\\n' \$(shasum -a 256 BUILDINFO-$1.json) >>MANIFEST"
}
rebi_late() { # both Linux BUILDINFOs lose their quickstart record
  echo "$(rebi x86_64-unknown-linux-gnu 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); del d["quickstart"]; json.dump(d,open(p,"w"))') && $(rebi aarch64-unknown-linux-gnu 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); del d["quickstart"]; json.dump(d,open(p,"w"))')"
}
mutate "a musl client not recorded static" "$(rebi x86_64-unknown-linux-gnu 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); del d["static"]; json.dump(d,open(p,"w"))')" "static"
mutate "a static target that is not the archive's" "$(rebi x86_64-unknown-linux-gnu 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); d["static"]["lfrg"]="x86_64-unknown-linux-gnu"; json.dump(d,open(p,"w"))')" "static"
mutate "a client archive no BUILDINFO lists" "$(rebi aarch64-unknown-linux-gnu 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); d["files"]=d["files"][:1]; json.dump(d,open(p,"w"))')" "BUILDINFO"
mutate "a BUILDINFO size that disagrees" "python3 -I -c 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); d[\"files\"][0][\"size\"]+=1; json.dump(d,open(p,\"w\"))' BUILDINFO-x86_64-unknown-linux-gnu.json && sed -i.b '/BUILDINFO-x86_64/d' MANIFEST && rm MANIFEST.b && printf '%s  %s\n' \$(shasum -a 256 BUILDINFO-x86_64-unknown-linux-gnu.json) >>MANIFEST" "size"
mutate "an archive with no BUILDINFO" "rm BUILDINFO-aarch64-apple-darwin.json && sed -i.b '/BUILDINFO-aarch64-apple-darwin/d' MANIFEST && rm MANIFEST.b" "BUILDINFO"
fresh; asm "$TMP/in/amd" "$TMP/in/mac"; rm -f "$TMP/m/MANIFEST"; ver
check "verify refuses: no MANIFEST" 1 "$rc" "$out" "MANIFEST"

# --- the image archives and the quick-start archive ---------------------------
QN="lanternfish-quickstart-$V.tar.gz"
fresh; asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
check "assemble: both Linux builds' quick-start archives, the same bytes: taken once" 0 "$rc" "$out" "  $QN\$"
truth "MANIFEST lists the quick-start archive once" "$([ "$(grep -c "  $QN\$" "$TMP/m/MANIFEST")" = 1 ]; echo $?)"
for a in amd64 arm64; do
  truth "MANIFEST lists the $a image archive" "$(grep -qE "^[0-9a-f]{64}  lanternfish-daemon-$V-$a\.tar\.gz\$" "$TMP/m/MANIFEST"; echo $?)"
done
# A public release (--complete) carries no image archive (R169: --try
# builds the image on the user's engine); an offline hand-over may.
out="$(bash "$RM" verify --complete "$TMP/m" 2>&1)"; rc=$?
check "verify --complete refuses a release with image archives" 1 "$rc" "$out" "lanternfish-daemon-$V-amd64.tar.gz: a public release carries no image archive"
ver
check "... while verify takes it (an offline hand-over)" 0 "$rc" "$out" "ok"
fresh; noimg; asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
out="$(bash "$RM" verify --complete "$TMP/m" 2>&1)"; rc=$?
check "verify --complete: every asset of the contract is there, no image" 0 "$rc" "$out" "complete"
fresh; noimg; asm "$TMP/in/amd" "$TMP/in/mac"
out="$(bash "$RM" verify --complete "$TMP/m" 2>&1)"; rc=$?
check "verify --complete refuses a release without the arm64 build" 1 "$rc" "$out" "not complete: no BUILDINFO-aarch64-unknown-linux-gnu.json, lanternfish-$V-aarch64-unknown-linux-gnu.tar.gz, lanternfish-client-$V-aarch64-unknown-linux-musl.tar.gz\$"
ver
check "... while verify takes it as a fragment" 0 "$rc" "$out" "ok"
fresh; noimg; out="$(bash "$RM" assemble --complete --out "$TMP/m" "$TMP/in/amd" "$TMP/in/arm" 2>&1)"; rc=$?
check "assemble --complete refuses a release without the macOS client" 1 "$rc" "$out" "not complete: no BUILDINFO-aarch64-apple-darwin.json"
truth "assemble --complete refused: no MANIFEST left" "$([ ! -e "$TMP/m/MANIFEST" ]; echo $?)"
fresh; noimg; out="$(bash "$RM" assemble --complete --out "$TMP/m" "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac" 2>&1)"; rc=$?
check "assemble --complete: the whole release" 0 "$rc" "$out" "ok, complete"
fresh; out="$(bash "$RM" assemble --complete --out "$TMP/m" "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac" 2>&1)"; rc=$?
check "assemble --complete refuses inputs with image archives" 1 "$rc" "$out" "a public release carries no image archive"
truth "assemble --complete with images refused: no MANIFEST left" "$([ ! -e "$TMP/m/MANIFEST" ]; echo $?)"
# A partial release (--partial): the Linux builds only, for the Linux install
# tests while the macOS build is not there. It is never a release.
fresh; noimg; out="$(bash "$RM" assemble --partial --out "$TMP/m" "$TMP/in/amd" "$TMP/in/arm" 2>&1)"; rc=$?
check "assemble --partial: the two Linux builds say they are partial" 0 "$rc" "$out" "PARTIAL: no macOS client, not a release"
out="$(bash "$RM" verify --partial "$TMP/m" 2>&1)"; rc=$?
check "verify --partial: says partial" 0 "$rc" "$out" "PARTIAL: no macOS client, not a release"
out="$(bash "$RM" verify --complete "$TMP/m" 2>&1)"; rc=$?
check "verify --complete refuses the partial release" 1 "$rc" "$out" "PARTIAL release (no macOS client), not a release"
truth "the partial MANIFEST itself says partial: it lists PARTIAL-NOT-A-RELEASE.txt" "$(grep -q '^[0-9a-f]\{64\}  PARTIAL-NOT-A-RELEASE.txt$' "$TMP/m/MANIFEST"; echo $?)"
out="$(bash "$RM" verify "$TMP/m" 2>&1)"; rc=$?
check "plain verify refuses the partial release (so does anything that verifies before signing)" 1 "$rc" "$out" "PARTIAL release (no macOS client), not a release"
mkdir -p "$TMP/renamed" && rm -rf "$TMP/renamed/release" && cp -R "$TMP/m" "$TMP/renamed/release"
out="$(bash "$RM" verify --complete "$TMP/renamed/release" 2>&1)"; rc=$?
check "a renamed copy is still refused by verify --complete" 1 "$rc" "$out" "PARTIAL release (no macOS client), not a release"
fresh; noimg; out="$(bash "$RM" assemble --complete --out "$TMP/m2" "$TMP/renamed/release" "$TMP/in/mac" 2>&1)"; rc=$?
check "a partial is not an input of another assembly" 1 "$rc" "$out" "PARTIAL release (no macOS client), not a release"
fresh; noimg; bash "$RM" assemble --partial --out "$TMP/m" "$TMP/in/amd" "$TMP/in/arm" >/dev/null 2>&1
fresh; noimg; out="$(bash "$RM" assemble --partial --out "$TMP/m" "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac" 2>&1)"; rc=$?
check "assemble --partial refuses a macOS client: with it the release is complete" 1 "$rc" "$out" "a partial release has no macOS client"
truth "assemble --partial refused: no MANIFEST left" "$([ ! -e "$TMP/m/MANIFEST" ]; echo $?)"
fresh; noimg; out="$(bash "$RM" assemble --partial --out "$TMP/m" "$TMP/in/amd" 2>&1)"; rc=$?
check "assemble --partial refuses one Linux build only" 1 "$rc" "$out" "not whole: no BUILDINFO-aarch64-unknown-linux-gnu.json"
fresh; out="$(bash "$RM" assemble --partial --out "$TMP/m" "$TMP/in/amd" "$TMP/in/arm" 2>&1)"; rc=$?
check "assemble --partial refuses image archives" 1 "$rc" "$out" "carries no image archive"
fresh; noimg; asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
out="$(bash "$RM" verify --partial "$TMP/m" 2>&1)"; rc=$?
check "verify --partial refuses the complete release" 1 "$rc" "$out" "a partial release has no macOS client"
out="$(bash "$RM" verify --partial --complete "$TMP/m" 2>&1)"; rc=$?
check "--partial and --complete together are a usage error" 2 "$rc" "$out" "usage"
# A fragment with its quick-start archive, then the rest.
fresh; noimg; rm -rf "$TMP/frag"; mkdir -p "$TMP/frag"; asm "$TMP/in/amd"; mv "$TMP/m" "$TMP/frag/amd"
asm "$TMP/frag/amd" "$TMP/in/arm" "$TMP/in/mac"
check "assemble: the amd64 fragment (quick start) plus the other builds" 0 "$rc" "$out" "  $QN\$"
out="$(bash "$RM" verify --complete "$TMP/m" 2>&1)"; rc=$?
check "... verify --complete passes" 0 "$rc" "$out" "complete"
# A fragment with its image (a hand-over), then the rest: verifies, not --complete.
fresh; rm -rf "$TMP/frag"; mkdir -p "$TMP/frag"; asm "$TMP/in/amd"; mv "$TMP/m" "$TMP/frag/amd"
asm "$TMP/frag/amd" "$TMP/in/arm" "$TMP/in/mac"
check "assemble: the amd64 fragment with its image, plus the other builds (a hand-over)" 0 "$rc" "$out" "lanternfish-daemon-$V-amd64.tar.gz\$"
out="$(bash "$RM" verify --complete "$TMP/m" 2>&1)"; rc=$?
check "... verify --complete refuses it" 1 "$rc" "$out" "a public release carries no image archive"

# The image archives are read.
img_case() { # NAME PATTERN image-args...: the amd64 image replaced, assembled
  local n="$1" pat="$2"; shift 2
  fresh; image "$TMP/in/amd" amd64 "$@"
  asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
  check "assemble refuses: an image archive $n" 1 "$rc" "$out" "$pat"
}
img_case "that loads as the -amd64 tag" "does not load as lanternfish/daemon:$V\|not exactly lanternfish/daemon:$V" "lanternfish/daemon:$V-amd64"
img_case "whose image is arm64" "the image is linux/arm64, not linux/amd64" "lanternfish/daemon:$V" arm64 arm64
img_case "whose daemon binary is arm64" "its lanternfish-daemon is arm64, not amd64" "lanternfish/daemon:$V" amd64 arm64
fresh; printf 'not an image' >"$TMP/in/amd/lanternfish-daemon-$V-amd64.tar.gz"; (cd "$TMP/in/amd" && shasum -a 256 "lanternfish-daemon-$V-amd64.tar.gz" >IMAGE-SHA256SUMS)
asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
check "assemble refuses: an image archive that is not an archive" 1 "$rc" "$out" "lanternfish-daemon-$V-amd64.tar.gz: archive-facts:"
fresh; rm -f "$TMP/in/arm/lanternfish-daemon-$V-arm64.tar.gz" "$TMP/in/arm/IMAGE-SHA256SUMS"
asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
check "assemble refuses: an image for amd64 but not for arm64, which is built" 1 "$rc" "$out" "no image archive for arm64"
fresh; rm -f "$TMP/in/arm/lanternfish-daemon-$V-arm64.tar.gz" "$TMP/in/arm/IMAGE-SHA256SUMS" "$TMP/in/amd/lanternfish-daemon-$V-amd64.tar.gz" "$TMP/in/amd/IMAGE-SHA256SUMS"
asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
check "assemble: no image at all is a release without images (not --complete)" 0 "$rc" "$out" "ok"
fresh; mkdir -p "$TMP/in/dup"; image "$TMP/in/dup" amd64
cp "$TMP/in/amd/BUILDINFO.json" "$TMP/in/dup/"; sed -i.b 's/x86_64-unknown-linux-gnu/x86_64-unknown-linux-gnux/' "$TMP/in/dup/BUILDINFO.json"; rm -f "$TMP/in/dup/BUILDINFO.json.b"
asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/dup"
check "assemble refuses: two amd64 image archives" 1 "$rc" "$out" "lanternfish-daemon-$V-amd64.tar.gz is given twice"

# The quick-start archive is read, and agrees across builds.
fresh; mkqs "$V" "$TMP/in/arm/$QN" 1765000001
(cd "$TMP/in/arm" && sed -i.b "/$QN/d" SHA256SUMS && rm SHA256SUMS.b && shasum -a 256 "$QN" >>SHA256SUMS)
asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
check "assemble refuses: quick-start archives that differ between builds" 1 "$rc" "$out" "$QN differs between the inputs"
qs_case() { # NAME VARIANT PATTERN [EPOCH]: both Linux builds carry that archive
  fresh
  mkqs "$V" "$TMP/bad.tar.gz" "${4:-1765000000}" "$2"
  for b in amd arm; do
    cp "$TMP/bad.tar.gz" "$TMP/in/$b/$QN"
    python3 -I - "$TMP/in/$b" "$QN" <<'EOF'
import hashlib, json, os, sys
d, q = sys.argv[1], sys.argv[2]
data = open(os.path.join(d, q), "rb").read()
b = json.load(open(os.path.join(d, "BUILDINFO.json")))
b["quickstart"] = {"name": q, "size": len(data), "sha256": hashlib.sha256(data).hexdigest()}
json.dump(b, open(os.path.join(d, "BUILDINFO.json"), "w"))
lines = [l for l in open(os.path.join(d, "SHA256SUMS")).read().splitlines() if not l.endswith("  " + q)]
open(os.path.join(d, "SHA256SUMS"), "w").write("\n".join(lines + [hashlib.sha256(data).hexdigest() + "  " + q]) + "\n")
EOF
  done
  asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
  check "assemble refuses: a quick-start archive $1" 1 "$rc" "$out" "$3"
}
qs_case "whose quickstart.sh is not stamped" unstamped "quickstart.sh is not stamped with $V"
qs_case "with a file the contract does not name" extra "holds 'lanternfish-quickstart-$V/smoke.sh'"
qs_case "whose quickstart.sh is not 0755" mode "quickstart.sh has mode 0o644, not 0o755"
qs_case "whose mtimes are not the build's" "" "has mtime 1, not the build's 1765000000" 1
mutate "a quick-start archive no BUILDINFO records" "$(rebi_late x86_64-unknown-linux-gnu)" "recorded by no linux BUILDINFO"
mutate "a quick-start record that disagrees with the MANIFEST" "$(rebi aarch64-unknown-linux-gnu 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); d["quickstart"]["sha256"]="0"*64; json.dump(d,open(p,"w"))')" "the sha256 of $QN disagrees"

# --- assemble refuses -------------------------------------------------------
fresh; linux "$TMP/in/odd" aarch64-unknown-linux-gnu arm64 "$V" fedcba9876543210fedcba9876543210fedcba98
asm "$TMP/in/amd" "$TMP/in/odd"
check "assemble refuses: two commits" 1 "$rc" "$out" "commit"
truth "assemble refused: no MANIFEST left" "$([ ! -e "$TMP/m/MANIFEST" ]; echo $?)"
fresh; linux "$TMP/in/odd" aarch64-unknown-linux-gnu arm64 0.2.0
asm "$TMP/in/amd" "$TMP/in/odd"
check "assemble refuses: two versions" 1 "$rc" "$out" "version"
fresh; linux "$TMP/in/dirty" aarch64-unknown-linux-gnu arm64 "$V-dirty"
asm "$TMP/in/dirty"
check "assemble refuses: a dirty build" 1 "$rc" "$out" "dirty"
fresh; echo x >>"$TMP/in/arm/lfrg"
asm "$TMP/in/arm"
check "assemble refuses: SHA256SUMS does not match" 1 "$rc" "$out" "SHA256SUMS"
fresh; asm "$TMP/in/amd" "$TMP/in/amd"
check "assemble refuses: one target twice" 1 "$rc" "$out" "twice"
fresh; mkdir -p "$TMP/m"; echo keep >"$TMP/m/notes.txt"
asm "$TMP/in/amd"
check "assemble refuses: a non-empty --out" 1 "$rc" "$out" "empty"
truth "assemble refused: the --out file is untouched" "$([ "$(cat "$TMP/m/notes.txt")" = keep ]; echo $?)"
fresh; out="$(bash "$RM" assemble "$TMP/in/amd" 2>&1)"; rc=$?
check "assemble refuses: no --out" 2 "$rc" "$out" "out"

# --- release-sign.sh --------------------------------------------------------
# Real ssh-keygen, throwaway Ed25519 keys made here in $TMP and removed with
# it; no real key is used or made. SSH_AUTH_SOCK is unset above, so the
# caller's agent is never reached; the one agent below is this test's own,
# on a socket in $TMP, killed on exit. The committed allowed_signers
# lists other keys, so the checks that need a listed key run on a copy of the script
# in $TMP/tree whose allowed_signers lists the throwaway key.
SSHKG="$(command -v ssh-keygen)" || { echo "release-manifest-test.sh: ABORT: no ssh-keygen"; exit 2; }
K="$TMP/keys"; mkdir -p "$K"; chmod 700 "$K"
"$SSHKG" -q -t ed25519 -N '' -C throwaway-listed -f "$K/k1" </dev/null
"$SSHKG" -q -t ed25519 -N '' -C throwaway-unlisted -f "$K/k2" </dev/null
"$SSHKG" -q -t ed25519 -N 'throwaway passphrase' -C throwaway-passphrase -f "$K/k3" </dev/null
cp "$K/k1.pub" "$K/k1pub-no-ext"
cp "$K/k1" "$K/k1b"; cp "$K/k2.pub" "$K/k1b.pub"
T1="$(cut -d' ' -f1,2 "$K/k1.pub")"
mkdir -p "$TMP/tree/scripts" "$TMP/tree/ops/release"
cp "$RS" "$TMP/tree/scripts/"; cp "$ROOT/ops/release/manifest.py" "$ROOT/ops/release/archive-facts.py" "$TMP/tree/ops/release/"
TAS="$TMP/tree/ops/release/allowed_signers"
listed() { printf '# throwaway\n%s\n' "$1" >"$TAS"; }
listed "release@lanternfish.io namespaces=\"lanternfish-release,lanternfish-installer\" $T1 throwaway"
sign() { out="$(bash "$RS" "$@" 2>&1 </dev/null)"; rc=$?; }
tsign() { out="$(bash "$TMP/tree/scripts/release-sign.sh" "$@" 2>&1 </dev/null)"; rc=$?; }
nosig() { truth "sign refused ($1): no MANIFEST.sig" "$([ ! -e "$TMP/m/MANIFEST.sig" ] && [ ! -L "$TMP/m/MANIFEST.sig" ]; echo $?)"; }

fresh; noimg; asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
sign "$TMP/m"
check "sign refuses: no --key" 2 "$rc" "$out" "key"
nosig "no --key"
sign --key "$TMP/no-such-key" "$TMP/m"
check "sign refuses: a key path that does not exist" 2 "$rc" "$out" "key"
sign --key "$K" "$TMP/m"
check "sign refuses: a key path that is a directory" 2 "$rc" "$out" "key"
nosig "directory"
sign --key "$K/k1" "$TMP/m"
check "sign refuses: a key the committed allowed_signers does not list" 1 "$rc" "$out" "not listed"
nosig "committed allowed_signers"
tsign --key "$K/k1.pub" "$TMP/m"
check "sign refuses: a .pub key (ssh-keygen would use an agent's key)" 2 "$rc" "$out" "private key"
nosig ".pub"
tsign --key "$K/k1pub-no-ext" "$TMP/m"
check "sign refuses: a public key without the .pub name" 2 "$rc" "$out" "private key"
tsign --key "$K/k2" "$TMP/m"
check "sign refuses: a private key that allowed_signers does not list" 1 "$rc" "$out" "not listed"
nosig "unlisted key"
tsign --key "$K/k3" "$TMP/m"
check "sign refuses: an unlisted passphrase key, without asking for the passphrase" 1 "$rc" "$out" "not listed"
listed "someone@example.org $T1"
tsign --key "$K/k1" "$TMP/m"
check "sign refuses: the key listed under another principal" 1 "$rc" "$out" "not listed"
listed "release@lanternfish.io namespaces=\"lanternfish-installer\" $T1"
tsign --key "$K/k1" "$TMP/m"
check "sign refuses: the key listed for another namespace only" 1 "$rc" "$out" "not listed"
nosig "other namespace"
listed "release@lanternfish.io namespaces=\"lanternfish-release,lanternfish-installer\" $T1 throwaway"
# An agent holding the listed key, reachable through SSH_AUTH_SOCK: a .pub
# is still refused (ssh-keygen -Y sign would sign with the agent's key).
# Its socket has a directory of its own in /tmp: the path of a socket is
# about 100 characters at most, and $TMP may be longer.
AGENT_DIR="$(mktemp -d /tmp/lf-agent.XXXXXX)" || exit 1
trap '[ -n "${SSH_AGENT_PID:-}" ] && kill "$SSH_AGENT_PID" 2>/dev/null; rm -rf "$TMP" "$AGENT_DIR"' EXIT
AGENT_OUT="$(ssh-agent -a "$AGENT_DIR/a.sock" -s </dev/null)" && eval "$AGENT_OUT" >/dev/null
unset SSH_AUTH_SOCK
SSH_AUTH_SOCK="$AGENT_DIR/a.sock" ssh-add -q "$K/k1" </dev/null 2>/dev/null
truth "the test's own agent holds the throwaway key" "$(SSH_AUTH_SOCK="$AGENT_DIR/a.sock" ssh-add -l 2>/dev/null | grep throwaway-listed >/dev/null; echo $?)"
out="$(SSH_AUTH_SOCK="$AGENT_DIR/a.sock" bash "$TMP/tree/scripts/release-sign.sh" --key "$K/k1.pub" "$TMP/m" 2>&1 </dev/null)"; rc=$?
check "sign refuses: a .pub key with an agent holding its private half" 2 "$rc" "$out" "private key"
nosig "agent"
tsign --key "$K/k1b" "$TMP/m"
check "sign refuses: a private key beside a .pub of another key" 1 "$rc" "$out" "sign failed"
nosig "mismatched .pub"
echo x >>"$TMP/m/lanternfish-client-$V-aarch64-apple-darwin.tar.gz"
tsign --key "$K/k1" "$TMP/m"
check "sign refuses: a directory that fails verify" 1 "$rc" "$out" "sha256"
nosig "verify"
fresh; noimg; bash "$RM" assemble --partial --out "$TMP/m" "$TMP/in/amd" "$TMP/in/arm" >/dev/null 2>&1
tsign --key "$K/k1" "$TMP/m"
check "sign refuses: a partial release (the MANIFEST says so)" 1 "$rc" "$out" "PARTIAL release (no macOS client), not a release"
nosig "partial"
fresh; noimg; asm "$TMP/in/amd" "$TMP/in/arm"
tsign --key "$K/k1" "$TMP/m"
check "sign refuses: a Linux-only MANIFEST without a marker (not complete)" 1 "$rc" "$out" "not complete: no BUILDINFO-aarch64-apple-darwin.json"
nosig "linux-only"
fresh; asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
tsign --key "$K/k1" "$TMP/m"
check "sign refuses: a complete release with image archives" 1 "$rc" "$out" "carries no image archive"
nosig "images"
# The signature is verified against allowed_signers after signing: a
# stand-in ssh-keygen that signs with the unlisted key is caught, and no
# MANIFEST.sig is left.
mkdir -p "$TMP/wrap"
{
  echo '#!/usr/bin/env bash'
  echo "real='$SSHKG' other='$K/k2'"
  cat <<'WRAP'
if [ "$1" = -Y ] && [ "$2" = sign ]; then
  a=("$@")
  for i in "${!a[@]}"; do [ "${a[$i]}" = -f ] && a[$((i + 1))]="$other"; done
  exec "$real" "${a[@]}"
fi
exec "$real" "$@"
WRAP
} >"$TMP/wrap/ssh-keygen"
chmod +x "$TMP/wrap/ssh-keygen"
fresh; noimg; asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
out="$(PATH="$TMP/wrap:$PATH" bash "$TMP/tree/scripts/release-sign.sh" --key "$K/k1" "$TMP/m" 2>&1 </dev/null)"; rc=$?
check "sign refuses: a signature that does not verify against allowed_signers" 1 "$rc" "$out" "verify"
nosig "post-sign verify"
tsign --key "$K/k1" "$TMP/m"
check "sign: a listed key signs a verified directory" 0 "$rc" "$out" "MANIFEST.sig"
# The release maintainer's documented step: the committed file plus one key line signs
# (re-read N-M1: the committed file must stay readable).
cp "$TMP/m/MANIFEST.sig" "$TMP/sig.keep"; rm -f "$TMP/m/MANIFEST.sig"
{ cat "$ROOT/ops/release/allowed_signers"; echo "release@lanternfish.io namespaces=\"lanternfish-release,lanternfish-installer\" $T1 throwaway"; } >"$TAS"
tsign --key "$K/k1" "$TMP/m"
check "sign: the committed allowed_signers plus the maintainer's one line signs" 0 "$rc" "$out" "MANIFEST.sig"
mv "$TMP/sig.keep" "$TMP/m/MANIFEST.sig"
truth "sign: MANIFEST.sig verifies (principal release@lanternfish.io, namespace lanternfish-release)" \
  "$("$SSHKG" -Y verify -f "$TAS" -I release@lanternfish.io -n lanternfish-release -s "$TMP/m/MANIFEST.sig" <"$TMP/m/MANIFEST" >/dev/null 2>&1; echo $?)"
truth "sign: the signature does not pass under the installer namespace" \
  "$(! "$SSHKG" -Y verify -f "$TAS" -I release@lanternfish.io -n lanternfish-installer -s "$TMP/m/MANIFEST.sig" <"$TMP/m/MANIFEST" >/dev/null 2>&1; echo $?)"
ver
check "verify: MANIFEST.sig is allowed beside the MANIFEST" 0 "$rc" "$out" "ok"
tsign --key "$K/k1" "$TMP/m"
check "sign refuses: a MANIFEST.sig already there" 1 "$rc" "$out" "already"
truth "release-sign.sh unsets SSH_AUTH_SOCK before any ssh-keygen" "$(grep -q '^unset SSH_AUTH_SOCK' "$RS"; echo $?)"

echo "release-manifest-test.sh: $CHECKS checks, $FAILS failed"
[ "$FAILS" = 0 ]
