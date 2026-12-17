#!/usr/bin/env bash
# Tests of scripts/release-finish.sh (the release maintainer's one local
# step after the release workflow) and of scripts/release-sign.sh's
# --installer mode. No docker, no cargo, no network, no real key.
#
# The release is a fixture: fake archives with the names and BUILDINFO
# records a real build writes, a real quick-start archive
# (quickstart-archive.sh --stage), and no image archive: a release carries
# none (R169). Fake image archives that archive-facts.py reads make an
# offline hand-over, which release-finish.sh refuses. The
# scripts run from a copy of the repository in a temporary git repository
# whose allowed_signers lists a throwaway Ed25519 key (made here, removed
# with the directory), so the commit and version checks have a checkout to
# compare with. The tap's formula generator is a stand-in that records its
# arguments. gh, brew, curl and every git subcommand that writes are
# stand-ins on PATH that record any call: the script must print the
# publish commands and run none of them.
set -uo pipefail
for v in $(compgen -e); do
  case "$v" in
    LF_*|LANTERNFISH_*|GIT_*|BASH_ENV|ENV|CDPATH|SSH_AUTH_SOCK|SSH_AGENT_PID) unset "$v" 2>/dev/null ;;
  esac
done
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
TMP="$(mktemp -d)" || exit 1
[ -d "$TMP" ] || exit 1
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
truth() { # name, condition result (0 = ok)
  CHECKS=$((CHECKS + 1))
  if [ "$2" = 0 ]; then echo "ok   $1"; else echo "FAIL $1"; FAILS=$((FAILS + 1)); fi
}

V=0.1.0
sha() { shasum -a 256 "$1" | cut -d' ' -f1; }
size() { wc -c <"$1" | tr -d ' '; }
SSHKG="$(command -v ssh-keygen)" || { echo "release-finish-test.sh: ABORT: no ssh-keygen"; exit 2; }
REAL_GIT="$(command -v git)" || { echo "release-finish-test.sh: ABORT: no git"; exit 2; }

# --- keys (throwaway) --------------------------------------------------------
K="$TMP/keys"; mkdir -p "$K"; chmod 700 "$K"
for k in k1 k2 k3; do "$SSHKG" -q -t ed25519 -N '' -C "throwaway-$k" -f "$K/$k" </dev/null; done
pubof() { cut -d' ' -f1,2 "$K/$1.pub"; }
BOTH="release@lanternfish.io namespaces=\"lanternfish-release,lanternfish-installer\" $(pubof k1)"
ONLY_RELEASE="release@lanternfish.io namespaces=\"lanternfish-release\" $(pubof k3)"

# --- the checkout: a copy of the release scripts in a git repository ---------
TREE="$TMP/tree"
mkdir -p "$TREE/scripts" "$TREE/ops/release" "$TREE/ops/install"
for f in release-finish.sh release-sign.sh release-manifest.sh release-installer.sh; do
  cp "$ROOT/scripts/$f" "$TREE/scripts/" 2>/dev/null || true
done
cp "$ROOT/ops/release/manifest.py" "$ROOT/ops/release/archive-facts.py" "$TREE/ops/release/"
cp "$ROOT/ops/install/install.sh.in" "$TREE/ops/install/"
printf '[workspace]\nmembers = []\n\n[workspace.package]\nversion = "%s"\nedition = "2024"\n' "$V" >"$TREE/Cargo.toml"
# k1: both namespaces (the release key); k3: lanternfish-release only.
# In place of the committed keys, as an installer holds two at most.
{ grep '^#' "$ROOT/ops/release/allowed_signers"; echo "$BOTH"; echo "$ONLY_RELEASE"; } >"$TREE/ops/release/allowed_signers"
G() { "$REAL_GIT" -C "$TREE" -c user.name=test -c user.email=test@example.invalid -c commit.gpgsign=false "$@"; }
G init -q
G add -A
G commit -q -m fixture
C="$(G rev-parse HEAD)"
FIN="$TREE/scripts/release-finish.sh"
RSIGN="$TREE/scripts/release-sign.sh"
RMAN="$TREE/scripts/release-manifest.sh"

# --- stand-ins on PATH: any publishing command is recorded -----------------
FB="$TMP/fakebin"; CALLS="$TMP/calls"; mkdir -p "$FB"; : >"$CALLS"
for t in gh brew curl wrangler npx docker; do
  printf '#!/bin/sh\necho "%s $*" >>"%s"\nexit 1\n' "$t" "$CALLS" >"$FB/$t"
  chmod +x "$FB/$t"
done
# git: the read-only subcommands pass through; anything else is recorded.
cat >"$FB/git" <<EOF
#!/bin/sh
for a in "\$@"; do
  case "\$a" in
    -C|-c) ;;
    rev-parse|status|diff|diff-index|ls-files|log|show|cat-file|config|update-index|symbolic-ref) exec "$REAL_GIT" "\$@" ;;
    -*) ;;
    *) case "\$a" in */*|*=*) continue ;; esac
       echo "git \$*" >>"$CALLS"; exit 1 ;;
  esac
done
exec "$REAL_GIT" "\$@"
EOF
chmod +x "$FB/git"
export PATH="$FB:$PATH"

# --- the tap: a stand-in generator that records its arguments --------------
TAP="$TMP/tap"; mkdir -p "$TAP/scripts"
cat >"$TAP/scripts/gen-lfrg-formula.py" <<'EOF'
import os, sys
a = sys.argv[1:]
if os.environ.get("FAKE_TAP_FAIL"):
    print("gen-lfrg-formula: refused (stand-in)", file=sys.stderr); sys.exit(1)
opt = dict(zip(a[0::2], a[1::2]))
with open(opt["--manifest"]) as f:
    head = f.readline().strip()
body = "# stand-in formula\n# version %s\n# base %s\n# manifest %s\n" % (opt["--version"], opt["--base-url"], head)
with open(opt["--out"], "w") as f:
    f.write(body)
EOF

TG() { "$REAL_GIT" -C "$TAP" -c user.name=test -c user.email=test@example.invalid -c commit.gpgsign=false "$@"; }
TG init -q
TG add -A
TG commit -q -m tap
TAPC="$(TG rev-parse HEAD)"

# --- fixture release (as release-manifest-test.sh builds it) ---------------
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
QS="$TMP/qs.tar.gz"
d="$(mktemp -d "$TMP/qs.XXXXXX")"
bash "$ROOT/ops/release/quickstart-archive.sh" --stage "$ROOT" "$d" "$V" >/dev/null ||
  { echo "release-finish-test.sh: ABORT: no quick-start fixture"; exit 2; }
python3 -I - "$d" "lanternfish-quickstart-$V" 1765000000 "$QS" <<'EOF'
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

linux() { # OUT TARGET ARCH [image]: one Linux build's output (with an image archive: an offline hand-over)
  local d="$1" t="$2" a="$3" m="${2%-gnu}-musl" q="lanternfish-quickstart-$V.tar.gz"
  mkdir -p "$d"
  echo "server $t" >"$d/lanternfish-$V-$t.tar.gz"
  echo "client $m" >"$d/lanternfish-client-$V-$m.tar.gz"
  cp "$QS" "$d/$q"
  echo "daemon $a" >"$d/lanternfish-daemon"; echo "cli $a" >"$d/lanternfish"; echo "lfrg $a" >"$d/lfrg"
  (cd "$d" && shasum -a 256 "lanternfish-$V-$t.tar.gz" "lanternfish-client-$V-$m.tar.gz" "$q" \
    lanternfish-daemon lanternfish lfrg >SHA256SUMS)
  cat >"$d/BUILDINFO.json" <<JSON
{
  "version": "$V",
  "commit": "$C",
  "source_date_epoch": 1765000000,
  "target": "$t",
  "toolchain": "rustc 1.100.1",
  "builder": "rust:1.100.1-slim-trixie@sha256:x",
  "cargo_lock_sha256": "00",
  "profile": "dist",
  "glibc_floor": {"lanternfish-daemon": "2.34", "lanternfish": "2.34"},
  "static": {"lfrg": "$m"},
  "files": [
    {"name": "lanternfish-$V-$t.tar.gz", "size": $(size "$d/lanternfish-$V-$t.tar.gz"), "sha256": "$(sha "$d/lanternfish-$V-$t.tar.gz")"},
    {"name": "lanternfish-client-$V-$m.tar.gz", "size": $(size "$d/lanternfish-client-$V-$m.tar.gz"), "sha256": "$(sha "$d/lanternfish-client-$V-$m.tar.gz")"}
  ],
  "quickstart": {"name": "$q", "size": $(size "$d/$q"), "sha256": "$(sha "$d/$q")"}
}
JSON
  if [ "${4:-}" = image ]; then
    python3 -I "$TMP/mkimg.py" "$d/lanternfish-daemon-$V-$a.tar.gz" "lanternfish/daemon:$V" "$a" "$a"
    (cd "$d" && shasum -a 256 "lanternfish-daemon-$V-$a.tar.gz" >IMAGE-SHA256SUMS)
  fi
}
darwin() { # OUT: the darwin-arm64 client build's output
  local d="$1" t=aarch64-apple-darwin
  mkdir -p "$d"
  echo "client $t" >"$d/lanternfish-client-$V-$t.tar.gz"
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
linux "$TMP/in/amd" x86_64-unknown-linux-gnu amd64
linux "$TMP/in/arm" aarch64-unknown-linux-gnu arm64
linux "$TMP/in/amdi" x86_64-unknown-linux-gnu amd64 image
linux "$TMP/in/armi" aarch64-unknown-linux-gnu arm64 image
darwin "$TMP/in/mac"
# srcs OUT-DIR VERSION [TOP]: an image-sources tar as release-image-sources.sh
# lays it out (an earlier artifact's; release-finish.sh ignores it)
srcs() {
  local d="$1" v="$2" top="${3:-lanternfish-image-sources-$2}"
  mkdir -p "$d"
  python3 -I - "$d/lanternfish-image-sources-$v.tar" "$top" <<'EOF'
import io, sys, tarfile
out, top = sys.argv[1], sys.argv[2]
with tarfile.open(out, "w", format=tarfile.GNU_FORMAT) as t:
    i = tarfile.TarInfo(top); i.type = tarfile.DIRTYPE; i.mode = 0o755; t.addfile(i)
    for n in ("README", "PACKAGES.tsv", "SOURCES.tsv"):
        d = ("%s\n" % n).encode()
        i = tarfile.TarInfo(top + "/" + n); i.size = len(d); i.mode = 0o644; t.addfile(i, io.BytesIO(d))
EOF
}
# art DIR: an unsigned workflow artifact: DIR/release (the assembled release)
art() {
  local d="$1"; shift
  rm -rf "$d"; mkdir -p "$d"
  bash "$RMAN" assemble --complete --out "$d/release" "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac" >/dev/null 2>&1 ||
    { echo "release-finish-test.sh: ABORT: assemble failed"; exit 2; }
}
art "$TMP/art"
cp -R "$TMP/art" "$TMP/art.orig"

OUT="$TMP/out"
fin() { rm -rf "$OUT"; out="$(bash "$FIN" "$@" 2>&1 </dev/null)"; rc=$?; }
std() { fin --version "$V" --key "$K/k1" --tap "$TAP" --tap-commit "$TAPC" --out "$OUT" "$@"; }
nothing() { # name: no OUT, no OUT.partial, nothing called
  truth "$1: nothing written" "$([ ! -e "$OUT" ] && [ ! -e "$OUT.partial" ]; echo $?)"
  truth "$1: no publishing command run" "$([ ! -s "$CALLS" ]; echo $?)"
}
verify_sig() { # file sig namespace [allowed_signers]
  "$SSHKG" -Y verify -f "${4:-$TREE/ops/release/allowed_signers}" -I release@lanternfish.io -n "$3" -s "$2" <"$1" >/dev/null 2>&1
}

truth "release-finish.sh exists" "$([ -f "$FIN" ]; echo $?)"

# --- the good case ---------------------------------------------------------
std "$TMP/art"
check "finish: a complete unsigned release" 0 "$rc" "$out" "PUBLISH"
truth "finish: no publishing command run" "$([ ! -s "$CALLS" ]; echo $?)"
for n in $(sed 1d "$TMP/art/release/MANIFEST" | awk '{print $2}') MANIFEST MANIFEST.sig; do
  truth "finish: release/$n is there" "$([ -f "$OUT/release/$n" ]; echo $?)"
done
truth "finish: release/ holds the MANIFEST's files, MANIFEST and MANIFEST.sig only" \
  "$([ "$(ls "$OUT/release" | wc -l | tr -d ' ')" = "$(( $(sed 1d "$TMP/art/release/MANIFEST" | wc -l) + 2 ))" ]; echo $?)"
out2="$(bash "$RMAN" verify --complete "$OUT/release" 2>&1)"
check "finish: release/ verifies --complete" 0 "$?" "$out2" "ok"
truth "finish: MANIFEST.sig verifies (lanternfish-release)" "$(verify_sig "$OUT/release/MANIFEST" "$OUT/release/MANIFEST.sig" lanternfish-release; echo $?)"
truth "finish: MANIFEST.sig does not pass as an installer signature" "$(! verify_sig "$OUT/release/MANIFEST" "$OUT/release/MANIFEST.sig" lanternfish-installer; echo $?)"
I="$OUT/installer/install.sh"
truth "finish: installer/install.sh is there" "$([ -f "$I" ]; echo $?)"
truth "finish: the installer pins the version" "$(grep -qx "  LF_VERSION='$V'" "$I"; echo $?)"
truth "finish: the installer's base URL is the release's (tag v$V)" \
  "$(grep -qx "  LF_BASE_URL='https://github.com/stillglow-dev/lanternfish/releases/download/v$V'" "$I"; echo $?)"
truth "finish: the installer holds the listed key" "$(grep -qF "$(pubof k1 | cut -d' ' -f2)" "$I"; echo $?)"
truth "finish: install.sh.sig verifies (lanternfish-installer)" "$(verify_sig "$I" "$I.sig" lanternfish-installer; echo $?)"
truth "finish: install.sh.sig does not pass as a manifest signature" "$(! verify_sig "$I" "$I.sig" lanternfish-release; echo $?)"
F="$OUT/tap/Formula/lfrg.rb"
truth "finish: the formula is written" "$([ -f "$F" ]; echo $?)"
truth "finish: the generator got the version" "$(grep -qx "# version $V" "$F"; echo $?)"
truth "finish: the generator got the release URL (tag v$V)" \
  "$(grep -qx "# base https://github.com/stillglow-dev/lanternfish/releases/download/v$V" "$F"; echo $?)"
truth "finish: the generator read the signed MANIFEST" "$(grep -qx "# manifest lanternfish-release $V" "$F"; echo $?)"
truth "finish: OUT holds release/, installer/, tap/ and PUBLISH.txt only (no image sources)" \
  "$([ "$(ls "$OUT" | tr '\n' ' ')" = "PUBLISH.txt installer release tap " ]; echo $?)"
P="$OUT/PUBLISH.txt"
truth "finish: PUBLISH.txt is written and printed" "$([ -f "$P" ] && grep -qF "$(sed -n 3p "$P")" <<<"$out"; echo $?)"
ln_of() { grep -n -- "$1" "$P" | head -1 | cut -d: -f1; }
a="$(ln_of 'gh release upload.*MANIFEST.sig')"; b="$(ln_of 'gh release upload.*install.sh.sig')"; f="$(ln_of 'Formula/lfrg.rb')"
truth "finish: publish order is assets, then installer, then formula" \
  "$([ -n "$a" ] && [ -n "$b" ] && [ -n "$f" ] && [ "$a" -lt "$b" ] && [ "$b" -lt "$f" ]; echo $?)"
truth "finish: the tag is v$V on the release commit" "$(grep -q "git tag -a v$V $C" "$P"; echo $?)"
truth "finish: the release is created from the existing tag only" "$(grep -q "gh release create v$V .*--verify-tag" "$P"; echo $?)"
truth "finish: the commands say they were not run" "$(grep -qi 'not been run\|nothing below has been run' "$P"; echo $?)"
truth "finish: PUBLISH.txt names no image archive, image sources or GPL source offer, held or not" \
  "$(! grep -qi 'lanternfish-daemon-\|image-sources\|IMAGE-SHA256SUMS\|GPL' "$P"; echo $?)"
truth "finish: PUBLISH.txt says the release carries no Docker image and --try builds it" \
  "$(grep -q 'no Docker image' "$P" && grep -q 'install.sh --try builds' "$P"; echo $?)"
i="$(ln_of 'gh release upload.*install.sh.sig')"; d="$(ln_of 'draft=false')"
truth "finish: the installer is attached to the draft, before it is made public" \
  "$([ -n "$i" ] && [ -n "$d" ] && [ "$i" -lt "$d" ]; echo $?)"
truth "finish: the input artifact is unchanged" "$(diff -r "$TMP/art" "$TMP/art.orig" >/dev/null; echo $?)"
rm -rf "$OUT"; mkdir -p "$OUT"; echo keep >"$OUT/x"
out="$(bash "$FIN" --version "$V" --key "$K/k1" --tap "$TAP" --tap-commit "$TAPC" --out "$OUT" "$TMP/art" 2>&1 </dev/null)"; rc=$?
check "finish refuses: OUT exists" 1 "$rc" "$out" "exists"
truth "finish refused: an existing OUT is left alone" "$([ "$(cat "$OUT/x")" = keep ] && [ "$(ls "$OUT")" = x ]; echo $?)"

# --- arguments ---------------------------------------------------------------
: >"$CALLS"
fin --key "$K/k1" --tap "$TAP" --tap-commit "$TAPC" --out "$OUT" "$TMP/art"
check "finish refuses: no --version" 2 "$rc" "$out" "version"
nothing "no --version"
fin --version "$V" --tap "$TAP" --tap-commit "$TAPC" --out "$OUT" "$TMP/art"
check "finish refuses: no --key" 2 "$rc" "$out" "key"
nothing "no --key"
fin --version "$V" --key "$K/k1" --out "$OUT" "$TMP/art"
check "finish refuses: no --tap" 2 "$rc" "$out" "tap"
fin --version "$V" --key "$K/k1" --tap "$TAP" --out "$OUT" "$TMP/art"
check "finish refuses: no --tap-commit" 2 "$rc" "$out" "tap-commit"
nothing "no --tap-commit"
fin --version "$V" --key "$K/k1" --tap "$TAP" --tap-commit "${TAPC%????}" --out "$OUT" "$TMP/art"
check "finish refuses: a short --tap-commit" 2 "$rc" "$out" "40 hex"
fin --version "$V" --key "$K/k1" --tap "$TAP" --tap-commit "$C" --out "$OUT" "$TMP/art"
check "finish refuses: the tap is not at --tap-commit" 1 "$rc" "$out" "not --tap-commit"
nothing "tap at another commit"
echo 'print("not the reviewed generator")' >>"$TAP/scripts/gen-lfrg-formula.py"
std "$TMP/art"
check "finish refuses: a changed generator in the tap" 1 "$rc" "$out" "tap checkout is not clean"
nothing "changed generator"
TG checkout -q -- scripts/gen-lfrg-formula.py
echo x >"$TAP/untracked"
std "$TMP/art"
check "finish refuses: an untracked file in the tap" 1 "$rc" "$out" "tap checkout is not clean"
rm -f "$TAP/untracked"
fin --version "$V" --key "$K/k1" --tap "$TAP" --tap-commit "$TAPC" "$TMP/art"
check "finish refuses: no --out" 2 "$rc" "$out" "out"
fin --version "v$V" --key "$K/k1" --tap "$TAP" --tap-commit "$TAPC" --out "$OUT" "$TMP/art"
check "finish refuses: a version with a v" 2 "$rc" "$out" "X.Y.Z"
fin --version "$V" --key "$K/k1" --tap "$TMP/no-such-tap" --out "$OUT" "$TMP/art"
check "finish refuses: a tap without the generator" 2 "$rc" "$out" "gen-lfrg-formula.py"
nothing "no generator"

# --- version and commit -----------------------------------------------------
fin --version 0.2.0 --key "$K/k1" --tap "$TAP" --tap-commit "$TAPC" --out "$OUT" "$TMP/art"
check "finish refuses: --version is not the release's" 1 "$rc" "$out" "0.2.0"
nothing "other version"
sed -i.b "s/^version = \"$V\"/version = \"0.3.0\"/" "$TREE/Cargo.toml"; rm -f "$TREE/Cargo.toml.b"
G commit -q -am "other version"
std "$TMP/art"
check "finish refuses: the checkout is another version" 1 "$rc" "$out" "0.3.0"
nothing "checkout version"
G reset -q --hard "$C"
G commit -q --allow-empty -m "a later commit"
std "$TMP/art"
check "finish refuses: the checkout is not the release commit" 1 "$rc" "$out" "commit"
nothing "checkout commit"
G reset -q --hard "$C"
echo x >"$TREE/stray"
std "$TMP/art"
check "finish refuses: a checkout with uncommitted files" 1 "$rc" "$out" "clean"
nothing "dirty checkout"
rm -f "$TREE/stray"
echo "# edit" >>"$TREE/ops/install/install.sh.in"
std "$TMP/art"
check "finish refuses: a checkout with a changed tracked file" 1 "$rc" "$out" "clean"
G checkout -q -- ops/install/install.sh.in

# --- the release directory ----------------------------------------------------
rm -rf "$TMP/inc"; mkdir -p "$TMP/inc"
bash "$RMAN" assemble --out "$TMP/inc/release" "$TMP/in/amd" "$TMP/in/arm" >/dev/null 2>&1
std "$TMP/inc"
check "finish refuses: an incomplete release (no macOS client)" 1 "$rc" "$out" "complete"
nothing "incomplete"
# A partial assembly (the workflow's release-partial/) is not a release.
rm -rf "$TMP/incp"; mkdir -p "$TMP/incp"
bash "$RMAN" assemble --partial --out "$TMP/incp/release-partial" "$TMP/in/amd" "$TMP/in/arm" >/dev/null 2>&1
std "$TMP/incp"
check "finish refuses: the partial assembly's directory (no release/)" 1 "$rc" "$out" "no release directory"
nothing "partial directory"
rm -rf "$TMP/incp2"; mkdir -p "$TMP/incp2"
bash "$RMAN" assemble --partial --out "$TMP/incp2/release" "$TMP/in/amd" "$TMP/in/arm" >/dev/null 2>&1
std "$TMP/incp2"
check "finish refuses: a partial assembly renamed release/" 1 "$rc" "$out" "PARTIAL release (no macOS client), not a release"
nothing "partial renamed"
std "$TMP/no-such-artifact"
check "finish refuses: no artifact directory" 1 "$rc" "$out" "release"
nothing "no artifact"
cp -R "$TMP/art" "$TMP/t1"; echo x >>"$TMP/t1/release/lanternfish-client-$V-aarch64-apple-darwin.tar.gz"
std "$TMP/t1"
check "finish refuses: an asset that does not match the MANIFEST" 1 "$rc" "$out" "sha256"
nothing "tampered"
rm -rf "$TMP/t1"; cp -R "$TMP/art" "$TMP/t1"; echo x >"$TMP/t1/release/extra.txt"
std "$TMP/t1"
check "finish refuses: a file the MANIFEST does not list" 1 "$rc" "$out" "extra.txt"
nothing "extra file"
rm -rf "$TMP/t1"; cp -R "$TMP/art" "$TMP/t1"; rm -f "$TMP/t1/release/MANIFEST"
std "$TMP/t1"
check "finish refuses: no MANIFEST" 1 "$rc" "$out" "MANIFEST"
nothing "no MANIFEST"

# --- no image archive, no image sources (R169) ------------------------------------
# An offline hand-over (image archives listed, assembled without --complete)
# is not a release: refused, nothing written.
rm -rf "$TMP/t1"; mkdir -p "$TMP/t1"
bash "$RMAN" assemble --out "$TMP/t1/release" "$TMP/in/amdi" "$TMP/in/armi" "$TMP/in/mac" >/dev/null 2>&1 ||
  { echo "release-finish-test.sh: ABORT: hand-over assemble failed"; exit 2; }
std "$TMP/t1"
check "finish refuses: a release that lists image archives" 1 "$rc" "$out" "carries no image archive"
nothing "image archives"
# An artifact that still holds image-sources/ (an earlier workflow's): the
# release is finished, and the sources are neither copied nor named.
rm -rf "$TMP/t1"; cp -R "$TMP/art" "$TMP/t1"; srcs "$TMP/t1/image-sources" "$V"
std "$TMP/t1"
check "finish: an artifact with an image-sources directory" 0 "$rc" "$out" "PUBLISH"
truth "finish: those sources are not copied, and PUBLISH.txt does not name them" \
  "$([ ! -e "$OUT/image-sources" ] && ! grep -qi 'image-sources' "$OUT/PUBLISH.txt"; echo $?)"
rm -rf "$OUT"; : >"$CALLS"

# --- signatures -----------------------------------------------------------------
fin --version "$V" --key "$K/k2" --tap "$TAP" --tap-commit "$TAPC" --out "$OUT" "$TMP/art"
check "finish refuses: a key allowed_signers does not list" 1 "$rc" "$out" "not listed"
nothing "unlisted key"
fin --version "$V" --key "$K/k1.pub" --tap "$TAP" --tap-commit "$TAPC" --out "$OUT" "$TMP/art"
check "finish refuses: a public key file" 2 "$rc" "$out" "private key"
nothing "public key"
truth "finish refused: the input still has no MANIFEST.sig" "$([ ! -e "$TMP/art/release/MANIFEST.sig" ]; echo $?)"
# A key listed for the manifest namespace only: the manifest would sign, the
# installer may not; nothing is left.
fin --version "$V" --key "$K/k3" --tap "$TAP" --tap-commit "$TAPC" --out "$OUT" "$TMP/art"
check "finish refuses: a key not listed for lanternfish-installer" 1 "$rc" "$out" "lanternfish-installer"
nothing "key for lanternfish-release only"
# Already signed: the signature is checked and kept, not made again.
rm -rf "$TMP/s1"; cp -R "$TMP/art" "$TMP/s1"
bash "$RSIGN" --key "$K/k1" "$TMP/s1/release" >/dev/null 2>&1
std "$TMP/s1"
check "finish: a release signed beforehand" 0 "$rc" "$out" "PUBLISH"
truth "finish: the earlier MANIFEST.sig is kept as it was" "$(cmp -s "$OUT/release/MANIFEST.sig" "$TMP/s1/release/MANIFEST.sig"; echo $?)"
rm -rf "$TMP/s2"; cp -R "$TMP/art" "$TMP/s2"; echo junk >"$TMP/s2/release/MANIFEST.sig"
std "$TMP/s2"
check "finish refuses: a MANIFEST.sig that does not verify" 1 "$rc" "$out" "MANIFEST.sig"
nothing "bad signature"
rm -rf "$TMP/s3"; cp -R "$TMP/art" "$TMP/s3"
"$SSHKG" -Y sign -f "$K/k2" -n lanternfish-release "$TMP/s3/release/MANIFEST" >/dev/null 2>&1
std "$TMP/s3"
check "finish refuses: a MANIFEST.sig by a key allowed_signers does not list" 1 "$rc" "$out" "MANIFEST.sig"
nothing "unlisted signature"
rm -rf "$TMP/s4"; cp -R "$TMP/art" "$TMP/s4"
"$SSHKG" -Y sign -f "$K/k1" -n lanternfish-installer "$TMP/s4/release/MANIFEST" >/dev/null 2>&1
std "$TMP/s4"
check "finish refuses: a MANIFEST.sig made in the installer namespace" 1 "$rc" "$out" "MANIFEST.sig"
nothing "installer-namespace signature"

# --- the formula generator ------------------------------------------------------
out="$(FAKE_TAP_FAIL=1 bash "$FIN" --version "$V" --key "$K/k1" --tap "$TAP" --tap-commit "$TAPC" --out "$OUT" "$TMP/art" 2>&1 </dev/null)"; rc=$?
check "finish refuses: the formula generator refuses" 1 "$rc" "$out" "gen-lfrg-formula"
nothing "generator refused"

# --- release-sign.sh --installer --------------------------------------------------
rm -rf "$TMP/i"; mkdir -p "$TMP/i"; printf '#!/bin/sh\necho hi\n' >"$TMP/i/install.sh"
out="$(bash "$RSIGN" --key "$K/k1" --installer "$TMP/i/install.sh" 2>&1 </dev/null)"; rc=$?
check "sign --installer: a listed key signs the script" 0 "$rc" "$out" "install.sh.sig"
truth "sign --installer: the signature verifies in lanternfish-installer" "$(verify_sig "$TMP/i/install.sh" "$TMP/i/install.sh.sig" lanternfish-installer; echo $?)"
truth "sign --installer: it does not pass as a manifest signature" "$(! verify_sig "$TMP/i/install.sh" "$TMP/i/install.sh.sig" lanternfish-release; echo $?)"
out="$(bash "$RSIGN" --key "$K/k1" --installer "$TMP/i/install.sh" 2>&1 </dev/null)"; rc=$?
check "sign --installer refuses: install.sh.sig already there" 1 "$rc" "$out" "already"
rm -f "$TMP/i/install.sh.sig"
out="$(bash "$RSIGN" --key "$K/k2" --installer "$TMP/i/install.sh" 2>&1 </dev/null)"; rc=$?
check "sign --installer refuses: an unlisted key" 1 "$rc" "$out" "not listed"
out="$(bash "$RSIGN" --key "$K/k1.pub" --installer "$TMP/i/install.sh" 2>&1 </dev/null)"; rc=$?
check "sign --installer refuses: a public key" 2 "$rc" "$out" "private key"
ln -s install.sh "$TMP/i/link.sh"
out="$(bash "$RSIGN" --key "$K/k1" --installer "$TMP/i/link.sh" 2>&1 </dev/null)"; rc=$?
check "sign --installer refuses: a link" 2 "$rc" "$out" "regular file"
out="$(bash "$RSIGN" --key "$K/k1" --installer "$TMP/i/install.sh" "$TMP/art/release" 2>&1 </dev/null)"; rc=$?
check "sign --installer refuses: a DIR as well" 2 "$rc" "$out" "not both"
out="$(bash "$RSIGN" --key "$K/k3" --installer "$TMP/i/install.sh" 2>&1 </dev/null)"; rc=$?
check "sign --installer refuses: a key listed for lanternfish-release only" 1 "$rc" "$out" "not listed"
truth "sign --installer refused: no install.sh.sig" "$([ ! -e "$TMP/i/install.sh.sig" ]; echo $?)"

echo "release-finish-test.sh: $CHECKS checks, $FAILS failed"
[ "$FAILS" = 0 ]
