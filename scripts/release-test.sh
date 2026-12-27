#!/usr/bin/env bash
# Tests of scripts/release.sh, ops/release/elf-arch.sh and the
# architecture and wait handling of ops/release/smoke.sh (R63), against a
# stand-in `docker` on PATH. No real docker, no cargo, no network: the
# stand-in writes the files a build would and logs every call.
#
# Nothing from the caller's environment steers the scripts under test
# (S-H1's audit): release.sh reads LF_RELEASE_PING_S, HOME and TMPDIR and
# runs git (GIT_DIR, GIT_WORK_TREE, GIT_INDEX_FILE and friends would point
# it, and this test's scratch commit, at another repository); smoke.sh
# reads LF_SMOKE_* and TMPDIR; docker reads DOCKER_HOST, DOCKER_CONTEXT
# and DOCKER_CONFIG; every bash reads BASH_ENV. All of these but HOME and
# TMPDIR are unset here. Every release.sh run gets --out under this test's
# scratch dir; docker is the stand-in (checked below, before any run), so
# no inherited variable can reach real Docker; HOME is only compared
# against, never written; the scratch repository is checked to be its own
# before anything is committed in it.
set -uo pipefail
for v in $(compgen -e); do
  case "$v" in
    LF_*|LANTERNFISH_*|DOCKER_*|COMPOSE_*|BUILDX_*|GIT_*|FAKE_*|SOURCE_DATE_EPOCH|BASH_ENV|ENV|CDPATH|*_proxy|*_PROXY)
      unset "$v" 2>/dev/null ;;
  esac
done

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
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
    echo "FAIL $1: found '$3' in:"
    printf '%s\n' "$2" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  else
    echo "ok   $1"
  fi
}

truth() { # name, condition result (0 = ok)
  CHECKS=$((CHECKS + 1))
  if [ "$2" = 0 ]; then echo "ok   $1"; else echo "FAIL $1"; FAILS=$((FAILS + 1)); fi
}

# elf FILE amd64|arm64|i386|be|riscv|text|short: a 20-byte header.
elf() {
  case "$2" in
    amd64) printf '\177ELF\002\001\001\000\000\000\000\000\000\000\000\000\002\000\076\000' >"$1" ;;
    arm64) printf '\177ELF\002\001\001\000\000\000\000\000\000\000\000\000\002\000\267\000' >"$1" ;;
    i386) printf '\177ELF\001\001\001\000\000\000\000\000\000\000\000\000\002\000\003\000' >"$1" ;;
    be) printf '\177ELF\002\002\001\000\000\000\000\000\000\000\000\000\000\002\000\076' >"$1" ;;
    riscv) printf '\177ELF\002\001\001\000\000\000\000\000\000\000\000\000\002\000\363\000' >"$1" ;;
    text) printf '#!/bin/sh\necho not an elf file\n' >"$1" ;;
    short) printf '\177ELF\002\001' >"$1" ;;
  esac
}

# --- elf-arch.sh ------------------------------------------------------------
EA="$ROOT/ops/release/elf-arch.sh"
for k in amd64 arm64; do
  elf "$TMP/e" "$k"
  out="$(bash "$EA" "$TMP/e" 2>&1)"
  check "elf-arch: $k" 0 $? "$out" "^$k\$"
done
for k in i386 be riscv text short; do
  elf "$TMP/e" "$k"
  out="$(bash "$EA" "$TMP/e" 2>&1)"
  rc=$?
  check "elf-arch: $k is refused" 1 "$rc" "x$out" "^x\$"
done
out="$(bash "$EA" "$TMP/missing" 2>&1)"
check "elf-arch: a missing file is refused" 1 $? "x$out" "^x\$"

# --- the stand-in docker ------------------------------------------------------
# FAKE_ENGINE      the engine's arch (docker version)
# FAKE_TARGET      BUILDINFO.json's target
# FAKE_TAR_TARGET  the tarball's triple (default FAKE_TARGET)
# FAKE_ELF         the binaries' ELF machine (amd64, arm64, ...)
# FAKE_LFRG_ELF    lfrg's ELF machine (default FAKE_ELF)
# FAKE_IMAGE_ARCH  what `docker image inspect` reports
# FAKE_LOG         every call, one line each
# FAKE_MAPS        what an emulated `cat /proc/self/maps` prints
# FAKE_DEAD_AFTER  answer this many calls, then fail every one ("gone")
# FAKE_HANG        `docker version` never returns (a stuck daemon)
# FAKE_SAVE_NAME   the name `docker save` writes into its archive (default:
#                  the name asked for); FAKE_SAVE_ARCH its config's arch
#                  (default FAKE_IMAGE_ARCH); FAKE_SAVE_ELF its daemon
#                  binary's machine (default FAKE_ELF); FAKE_SAVE_TWO a
#                  second image (other/x:y) in the same archive;
#                  FAKE_SAVE_STORE=classic the classic store's layout
#                  (default: containerd's, as Docker Desktop saves)
# FAKE_QS          the quick-start archive the build writes: good (default),
#                  none, or stale (quickstart.sh not stamped)
# FAKE_RUNNING     a container name `docker inspect` reports as running
# mkqs.py PARENT NAME EPOCH OUT: the quick-start archive of a staged
# directory, laid out as quickstart-archive.sh lays it out (the stand-in
# build cannot run GNU tar; the bytes are not the release's).
cat >"$TMP/mkqs.py" <<'PYEOF'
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
PYEOF
# fakesave.py NAME ARCH DAEMON TWO STORE: a `docker save` archive on stdout,
# laid out as Docker 25+ writes it: blobs/sha256/<digest> (config, one
# layer holding DAEMON as usr/local/bin/lanternfish-daemon, the OCI
# manifest), manifest.json (RepoTags), index.json (the containerd name
# annotations) and oci-layout. STORE containerd: index.json points at an
# image index holding the manifest and an attestation, as Docker Desktop's
# store saves it; classic: at the manifest, plus `repositories`. TWO: a
# second image, other/x:y, in the same archive.
cat >"$TMP/fakesave.py" <<'PYEOF'
import hashlib, io, json, sys, tarfile
name, arch, daemon, two, store = sys.argv[1:6]
blobs = {}
def blob(data):
    h = hashlib.sha256(data).hexdigest()
    blobs[h] = data
    return h, len(data)
lb = io.BytesIO()
with tarfile.open(fileobj=lb, mode="w") as lt:
    for dname in ("usr", "usr/local", "usr/local/bin"):
        i = tarfile.TarInfo(dname); i.type = tarfile.DIRTYPE; i.mode = 0o755; lt.addfile(i)
    data = open(daemon, "rb").read()
    i = tarfile.TarInfo("usr/local/bin/lanternfish-daemon"); i.size = len(data); i.mode = 0o755
    lt.addfile(i, io.BytesIO(data))
layer, lsize = blob(lb.getvalue())
cfg, csize = blob(json.dumps({"architecture": arch, "os": "linux", "rootfs": {"type": "layers", "diff_ids": ["sha256:" + layer]}}).encode())
man, msize = blob(json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
    "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": "sha256:" + cfg, "size": csize},
    "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": "sha256:" + layer, "size": lsize}]}).encode())
top, tsize, ttype = man, msize, "application/vnd.oci.image.manifest.v1+json"
if store == "containerd":
    att, asize = blob(json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": "sha256:" + cfg, "size": csize},
        "layers": []}).encode())
    top, tsize = blob(json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json", "manifests": [
        {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": "sha256:" + man, "size": msize, "platform": {"architecture": arch, "os": "linux"}},
        {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": "sha256:" + att, "size": asize, "platform": {"architecture": "unknown", "os": "unknown"},
         "annotations": {"vnd.docker.reference.digest": "sha256:" + man, "vnd.docker.reference.type": "attestation-manifest"}}]}).encode())
    ttype = "application/vnd.oci.image.index.v1+json"
names = [name] + (["other/x:y"] if two else [])
def ann(n):
    return {"io.containerd.image.name": "docker.io/" + n, "org.opencontainers.image.ref.name": n.rsplit(":", 1)[1]}
index = {"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json",
         "manifests": [{"mediaType": ttype, "digest": "sha256:" + top, "size": tsize, "annotations": ann(n)} for n in names]}
manifest = [{"Config": "blobs/sha256/" + cfg, "RepoTags": [n], "Layers": ["blobs/sha256/" + layer]} for n in names]
out = tarfile.open(fileobj=sys.stdout.buffer, mode="w|")
def add(n, data=None, d=False):
    i = tarfile.TarInfo(n)
    if d:
        i.type = tarfile.DIRTYPE; i.mode = 0o755; out.addfile(i)
    else:
        i.size = len(data); i.mode = 0o444; out.addfile(i, io.BytesIO(data))
add("blobs", d=True); add("blobs/sha256", d=True)
for h in sorted(blobs):
    add("blobs/sha256/" + h, blobs[h])
add("index.json", json.dumps(index, separators=(",", ":")).encode())
add("manifest.json", json.dumps(manifest, separators=(",", ":")).encode())
add("oci-layout", b'{"imageLayoutVersion":"1.0.0"}')
if store == "classic":
    repos = {}
    for n in names:
        r, t = n.rsplit(":", 1)
        repos.setdefault(r, {})[t] = cfg
    add("repositories", json.dumps(repos, separators=(",", ":")).encode())
out.close()
PYEOF
mkdir -p "$TMP/bin"
cat >"$TMP/bin/docker" <<EOF
#!/usr/bin/env bash
ELF_OF() { bash "$TMP/elf.sh" "\$1" "\$2"; }
EOF
cat >>"$TMP/bin/docker" <<'EOF'
echo "docker $*" >>"$FAKE_LOG"
if [ -n "${FAKE_DEAD_AFTER:-}" ]; then
  n=$(($(cat "$FAKE_LOG.n" 2>/dev/null || echo 0) + 1)); echo "$n" >"$FAKE_LOG.n"
  if [ "$n" -gt "$FAKE_DEAD_AFTER" ]; then
    echo "Cannot connect to the Docker daemon" >&2; exit 1
  fi
fi
if [ -n "${FAKE_HANG:-}" ] && [ "$1" = version ]; then exec sleep 30; fi
case "$1" in
  version) echo "${FAKE_ENGINE}"; exit 0 ;;
  buildx)
    dest="" ver="" sde=""
    for a in "$@"; do
      case "$a" in
        type=local,dest=*) dest="${a#type=local,dest=}" ;;
        LF_VERSION=*) ver="${a#LF_VERSION=}" ;;
        SOURCE_DATE_EPOCH=*) sde="${a#SOURCE_DATE_EPOCH=}" ;;
      esac
    done
    if [ -n "$dest" ]; then
      t="${FAKE_TARGET}" tt="${FAKE_TAR_TARGET:-$FAKE_TARGET}"
      printf '{\n  "version": "%s",\n  "target": "%s",\n  "source_date_epoch": %s,\n  "profile": "dist"\n}\n' "$ver" "$t" "$sde" >"$dest/BUILDINFO.json"
      echo tar >"$dest/lanternfish-$ver-$tt.tar.gz"
      ct="${tt%-gnu}-musl"
      echo tar >"$dest/lanternfish-client-$ver-$ct.tar.gz"
      ELF_OF "$dest/lanternfish-daemon" "$FAKE_ELF"
      ELF_OF "$dest/lanternfish" "$FAKE_ELF"
      ELF_OF "$dest/lfrg" "${FAKE_LFRG_ELF:-$FAKE_ELF}"
      q="lanternfish-quickstart-$ver.tar.gz" qs=""
      if [ "${FAKE_QS:-good}" != none ]; then
        qd="$(mktemp -d)"
        bash "$QSA" --stage "$QSROOT" "$qd" "$ver"
        [ "${FAKE_QS:-good}" != stale ] || sed -i.b 's/^LF_VERSION_DEFAULT=.*/LF_VERSION_DEFAULT="@LF_VERSION@"/' "$qd/lanternfish-quickstart-$ver/quickstart.sh"
        rm -f "$qd/lanternfish-quickstart-$ver/quickstart.sh.b"
        python3 -I "$MKQS" "$qd" "lanternfish-quickstart-$ver" "$sde" "$dest/$q"
        rm -rf "$qd"; qs="$q"
      fi
      (cd "$dest" && shasum -a 256 "lanternfish-$ver-$tt.tar.gz" "lanternfish-client-$ver-$ct.tar.gz" $qs lanternfish-daemon lanternfish lfrg >SHA256SUMS)
    fi
    exit 0 ;;
  image)
    case "$4" in
      '{{.Os}}/{{.Architecture}}') echo "linux/${FAKE_IMAGE_ARCH}" ;;
      '{{.Architecture}}') echo "${FAKE_IMAGE_ARCH}" ;;
      '{{.Config.User}}') echo "10001:10001" ;;
      '{{.Size}}') echo 1000000 ;;
    esac
    exit 0 ;;
  save)
    # A docker save archive as Docker 25+ writes it (fakesave.py):
    # manifest.json, index.json (OCI), blobs named by digest; a classic
    # store (FAKE_SAVE_STORE=classic) adds `repositories`.
    d="$(mktemp -d)"
    ELF_OF "$d/daemon" "${FAKE_SAVE_ELF:-$FAKE_ELF}"
    python3 -I "$FAKESAVE" "${FAKE_SAVE_NAME:-$2}" "${FAKE_SAVE_ARCH:-$FAKE_IMAGE_ARCH}" "$d/daemon" "${FAKE_SAVE_TWO:-}" "${FAKE_SAVE_STORE:-containerd}"
    rc=$?; rm -rf "$d"; exit $rc ;;
  inspect)
    case "$3" in '{{.State.Running}}') [ "$4" = "${FAKE_RUNNING:-}" ] && echo true || echo false ;; esac
    exit 0 ;;
  create) echo fakeid; exit 0 ;;
  cp) for a in "$@"; do last="$a"; done; ELF_OF "$last" "${FAKE_ELF}"; exit 0 ;;
  port) echo "127.0.0.1:1"; exit 0 ;;
  run)
    case " $* " in *" -i "*) cat >/dev/null ;; esac
    case " $* " in *" --version "*) echo "git version 2.47.3" ;; esac
    case " $* " in *" /proc/self/maps "*) printf '%s\n' "${FAKE_MAPS:-}" ;; esac
    exit 0 ;;
  *) exit 0 ;;
esac
EOF
chmod +x "$TMP/bin/docker"
{ echo 'f="$1"; k="$2"'; declare -f elf; echo 'elf "$f" "$k"'; } >"$TMP/elf.sh"
export PATH="$TMP/bin:$PATH" FAKE_LOG="$TMP/log" FAKESAVE="$TMP/fakesave.py" MKQS="$TMP/mkqs.py" LC_ALL=C
export QSA="$ROOT/ops/release/quickstart-archive.sh" QSROOT="$ROOT"
AF0="$ROOT/ops/release/archive-facts.py"
[ "$(command -v docker)" = "$TMP/bin/docker" ] || { echo "release-test.sh: ABORT: docker is not the stand-in; nothing run"; exit 2; }

VER="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml")"
# The version release.sh gives this tree: -dirty with any change or
# untracked file (--allow-dirty marks it), as release.sh decides.
DV="$VER"
[ -z "$(git -C "$ROOT" status --porcelain --untracked-files=normal)" ] || DV="$VER-dirty"

rel() { # env assignments are the caller's; args to release.sh
  : >"$FAKE_LOG"; rm -f "$FAKE_LOG.n"
  rm -rf "$TMP/out" "$TMP/out.partial"
  bash "$ROOT/scripts/release.sh" --allow-dirty --out "$TMP/out" "$@" >"$TMP/o" 2>&1
  echo $? >"$TMP/rc"
}
arm() { unset FAKE_LFRG_ELF FAKE_DEAD_AFTER FAKE_HANG FAKE_MAPS FAKE_SAVE_NAME FAKE_SAVE_ARCH FAKE_SAVE_ELF FAKE_SAVE_TWO FAKE_SAVE_STORE FAKE_QS FAKE_RUNNING; export FAKE_ENGINE=arm64 FAKE_TARGET=aarch64-unknown-linux-gnu FAKE_ELF=arm64 FAKE_IMAGE_ARCH=arm64; unset FAKE_TAR_TARGET; }
amd() { unset FAKE_LFRG_ELF FAKE_DEAD_AFTER FAKE_HANG FAKE_MAPS FAKE_SAVE_NAME FAKE_SAVE_ARCH FAKE_SAVE_ELF FAKE_SAVE_TWO FAKE_SAVE_STORE FAKE_QS FAKE_RUNNING; export FAKE_ENGINE=arm64 FAKE_TARGET=x86_64-unknown-linux-gnu FAKE_ELF=amd64 FAKE_IMAGE_ARCH=amd64; unset FAKE_TAR_TARGET; }

# --- release.sh -------------------------------------------------------------
arm; rel
check "native arm64 build is checked" 0 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "linux/arm64 checked: aarch64-unknown-linux-gnu"
check "native build passes --platform linux/arm64" 0 0 "$(cat "$FAKE_LOG")" "--platform linux/arm64"

amd; rel --platform linux/amd64
check "amd64 build on an arm64 engine is checked" 0 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "linux/amd64 checked: x86_64-unknown-linux-gnu"

amd; export FAKE_TARGET=aarch64-unknown-linux-gnu FAKE_ELF=arm64; rel --platform linux/amd64
check "amd64 asked, arm64 built (single-platform base): refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "ARCH MISMATCH: BUILDINFO.json target is 'aarch64-unknown-linux-gnu'"

amd; export FAKE_ELF=arm64; rel --platform linux/amd64
check "amd64 BUILDINFO but arm64 binaries: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "ARCH MISMATCH: lanternfish-daemon is arm64"

amd; export FAKE_LFRG_ELF=arm64; rel --platform linux/amd64
check "amd64 build with an arm64 lfrg (R127): refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "ARCH MISMATCH: lfrg is arm64"

arm; rel
for f in "lanternfish-client-$DV-aarch64-unknown-linux-musl.tar.gz" lfrg; do
  check "the output keeps $f (R127)" 0 "$([ -f "$TMP/out/$f" ]; echo $?)" "$f" "."
done
arm; rel; rel
check "a previous output with the client files is replaced (R127)" 0 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "linux/arm64 checked"

arm; rel --platform darwin/arm64 --image
check "darwin/arm64 with --image: refused" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "client only"
lacks "darwin/arm64 with --image: no docker call" "$(cat "$FAKE_LOG")" "buildx"
arm; rel --platform darwin/arm64 --check-reproducible
check "darwin/arm64 with --check-reproducible: refused" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "client only"
arm; rel --platform windows/amd64
check "an unknown platform: refused" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "darwin/arm64"

amd; export FAKE_ELF=text; rel --platform linux/amd64
check "binaries that are not ELF: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "ARCH MISMATCH: lanternfish-daemon is not a 64-bit"

amd; export FAKE_TAR_TARGET=aarch64-unknown-linux-gnu; rel --platform linux/amd64
check "tarball with the wrong triple: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "ARCH MISMATCH: no lanternfish-.*-x86_64-unknown-linux-gnu.tar.gz"

amd; rel --platform linux/amd64 --image
check "foreign --image without --tag: refused" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "needs --tag"
lacks "foreign --image without --tag: nothing built" "$(cat "$FAKE_LOG")" "buildx"

amd; rel --platform linux/amd64 --image --tag lanternfish/daemon:pilot-amd64
check "foreign --image with --tag: built" 0 "$(cat "$TMP/rc")" "$(cat "$FAKE_LOG")" "--load -t lanternfish/daemon:pilot-amd64 \.\$"
lacks "foreign --image with --tag: the version tag is not moved" "$(cat "$FAKE_LOG")" "-t lanternfish/daemon:$VER"

arm; rel --image
check "native --image: both version tags, as before" 0 "$(cat "$TMP/rc")" "$(cat "$FAKE_LOG")" "--load -t lanternfish/daemon:$VER[-a-z]* -t lanternfish/daemon:$VER[-a-z]*-[0-9a-f]\{12\} \.\$"

arm; rel --image --tag lanternfish/daemon:mine
check "native --image with --tag: that tag only" 0 "$(cat "$TMP/rc")" "$(cat "$FAKE_LOG")" "--load -t lanternfish/daemon:mine \.\$"
lacks "native --image with --tag: the version tag is not moved" "$(cat "$FAKE_LOG")" "-t lanternfish/daemon:$VER"

arm; export FAKE_IMAGE_ARCH=amd64; rel --image
check "loaded image of the wrong arch: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "ARCH MISMATCH: lanternfish/daemon:$VER.* is linux/amd64, --platform linux/arm64"

amd; rel --platform linux/amd64 --image-archive --tag lanternfish/daemon:pilot-amd64
check "--image-archive --tag saves that tag" 0 "$(cat "$TMP/rc")" "$(cat "$FAKE_LOG")" "^docker save lanternfish/daemon:pilot-amd64\$"
check "--image-archive names the archive by arch" 0 0 "$(ls "$TMP/out")" "lanternfish-daemon-$VER.*-amd64.tar.gz"

arm; rel --image-archive
check "native --image-archive saves the version tag, as before" 0 "$(cat "$TMP/rc")" "$(cat "$FAKE_LOG")" "^docker save lanternfish/daemon:$VER[-a-z]*\$"

arm; rel --image --tag lanternfish/daemon:mine-amd64
check "native --image with the other arch's suffix: refused" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "ends in -amd64, but this is a linux/arm64 image"
lacks "native --image with the other arch's suffix: nothing built" "$(cat "$FAKE_LOG")" "buildx"
arm; rel --image --tag lanternfish/daemon:mine-arm64
check "native --image with its own suffix: built" 0 "$(cat "$TMP/rc")" "$(cat "$FAKE_LOG")" "--load -t lanternfish/daemon:mine-arm64 \.\$"

arm; rel --tag lanternfish/daemon:x
check "--tag without --image: refused" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "pass --image"

arm; rel --image --tag other/daemon:x
check "--tag outside lanternfish/: refused" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "lanternfish/<name>:<tag>"

arm; rel --platform linux/arm/v7
check "an unsupported --platform: refused" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "must be linux/arm64, linux/amd64 or darwin/arm64"

arm; export FAKE_ENGINE=s390x; rel
check "unknown engine arch without --platform: refused" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "pass --platform"

arm; export FAKE_ENGINE=s390x; rel --platform linux/arm64 --image
check "unknown engine arch with --image: --tag required" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "needs --tag"

# --- smoke.sh: architecture and waits ---------------------------------------
smoke() { # args to smoke.sh
  : >"$FAKE_LOG"; rm -f "$FAKE_LOG.n"
  bash "$ROOT/ops/release/smoke.sh" "$@" >"$TMP/o" 2>&1
  echo $? >"$TMP/rc"
}
export LF_SMOKE_ANSWER_TRIES=1

amd; smoke --image lanternfish/daemon:t --expect-arch amd64
check "smoke: an amd64 image on an arm64 engine is emulated (not by rosetta)" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "smoke.sh: FAIL (emulated by an emulator (not rosetta): an amd64 image on the arm64 engine)"
check "smoke: leftovers of an interrupted run are removed first" 0 0 "$(head -6 "$FAKE_LOG")" "rm -f -v lf-smoke-daemon lf-smoke-git lf-smoke-probe"
check "smoke: the image's containers never pull" 0 0 "$(cat "$FAKE_LOG")" "create --name lf-smoke-probe --platform linux/amd64 --pull never"
check "smoke: architecture line" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "image amd64, binary amd64, engine arm64"
check "smoke: LF_SMOKE_ANSWER_TRIES=1 stops after one try" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "alice NewHttpClient: got"
lacks "smoke: the probe container is removed" "$(grep -c "rm -f -v lf-smoke-probe" "$FAKE_LOG")" "^0\$"
# The image declares a VOLUME: without -v the probe's anonymous volume stays
# (the first native smoke run left one, and its own volume guard failed it).
lacks "smoke: the probe goes with its anonymous volume" "$(cat "$FAKE_LOG")" "rm -f lf-smoke-probe"

arm; smoke --image lanternfish/daemon:t
check "smoke: native image, no emulated label" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "smoke.sh: FAIL\$"

amd; export FAKE_ELF=arm64; smoke --image lanternfish/daemon:t
check "smoke: image says amd64, binary is arm64: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "ARCH MISMATCH: the image says amd64, its lanternfish-daemon is arm64"
lacks "smoke: a mismatch stops before the run" "$(cat "$FAKE_LOG")" "docker run -d --name lf-smoke-daemon"

amd; smoke --image lanternfish/daemon:t --expect-arch arm64
check "smoke: --expect-arch arm64 with an amd64 image: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "ARCH MISMATCH: the image is amd64, --expect-arch arm64"

arm; smoke --image lanternfish/daemon:t --expect-arch x86
check "smoke: a bad --expect-arch is a usage error" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "must be amd64 or arm64"

arm; LF_SMOKE_HEALTH_TRIES=0 smoke --image lanternfish/daemon:t
check "smoke: a zero wait is a usage error" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "whole numbers from 1"

arm; LF_SMOKE_HEALTH_TIMEOUT_S=30 smoke --image lanternfish/daemon:t
check "smoke: LF_SMOKE_HEALTH_TIMEOUT_S reaches the container" 1 "$(cat "$TMP/rc")" "$(cat "$FAKE_LOG")" "--health-timeout 30s"
arm; smoke --image lanternfish/daemon:t
lacks "smoke: no --health-timeout by default" "$(cat "$FAKE_LOG")" "--health-timeout"
check "smoke: 120 tries by default" 0 0 "$(grep -c 'seq 1 "$ANSWER_TRIES"' "$ROOT/ops/release/smoke.sh"; grep -n 'LF_SMOKE_ANSWER_TRIES:-120' "$ROOT/ops/release/smoke.sh")" "ANSWER_TRIES:-120"

amd; export FAKE_MAPS="7ffe0000-7fff0000 r-xp 00000000 00:00 0 /run/rosetta/rosetta"; smoke --image lanternfish/daemon:t
check "smoke: Rosetta read from the run, not assumed" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "FAIL (emulated by rosetta: an amd64 image"
amd; export FAKE_MAPS="4000000000-4000001000 r-xp 0 00:00 0 /usr/libexec/qemu-x86_64"; smoke --image lanternfish/daemon:t
check "smoke: without rosetta's mapping, qemu is not claimed" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "FAIL (emulated by an emulator (not rosetta): an amd64 image"

arm; export FAKE_RUNNING=lf-smoke-git; smoke --image lanternfish/daemon:t
check "smoke: refuses while another smoke runs" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "another smoke is running (lf-smoke-git is up)"
lacks "smoke: refusing removes nothing" "$(cat "$FAKE_LOG")" "docker rm\|docker volume rm\|docker network rm"

out="$(bash "$ROOT/scripts/release.sh" --help 2>&1)"
check "release.sh --help prints its whole header" 0 $? "$out" "which marks the version .-dirty.\.\$"
lacks "release.sh --help prints no code" "$out" "^set -euo"

# --- release.sh: foreign tags (H1) ------------------------------------------
COMMIT12="$(git -C "$ROOT" rev-parse HEAD | cut -c1-12)"
for t in "$VER" "$VER-dirty" "$DV-$COMMIT12" "$VER-$COMMIT12" "mine" "$VER-arm64"; do
  amd; rel --platform linux/amd64 --image-archive --tag "lanternfish/daemon:$t"
  check "foreign --tag lanternfish/daemon:$t: refused" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "native release or the quick start uses\|must end in -amd64"
  lacks "foreign --tag lanternfish/daemon:$t: nothing built" "$(cat "$FAKE_LOG")" "buildx"
done
amd; rel --platform linux/amd64 --image-archive --tag "lanternfish/daemon:$DV-amd64"
check "foreign archive: built under the -amd64 tag, published as the version" 0 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "loads as lanternfish/daemon:$DV; the local image keeps its tag lanternfish/daemon:$DV-amd64"
check "foreign archive: no local tag but its own" 0 0 "$(grep -o -- ' -t [^ ]*' "$FAKE_LOG" | sort -u)" "^ -t lanternfish/daemon:$DV-amd64\$"
lacks "foreign archive: the site needs no LF_IMAGE" "$(cat "$TMP/o")" "LF_IMAGE="
arm; rel --platform linux/arm64/v8
check "--platform linux/arm64/v8 is taken as linux/arm64" 0 "$(cat "$TMP/rc")" "$(cat "$FAKE_LOG")" "--platform linux/arm64 "

# --- release.sh: the archive is read (M1, L9) --------------------------------
amd; export FAKE_SAVE_ARCH=arm64; rel --platform linux/amd64 --image-archive --tag "lanternfish/daemon:$DV-amd64"
check "archive whose config says arm64: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "ARCH MISMATCH: the archive's image is linux/arm64"
amd; export FAKE_SAVE_ELF=arm64; rel --platform linux/amd64 --image-archive --tag "lanternfish/daemon:$DV-amd64"
check "archive whose daemon binary is arm64: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "ARCH MISMATCH: the archive's lanternfish-daemon is arm64"
arm; export FAKE_SAVE_NAME=lanternfish/daemon:other; rel --image-archive
check "archive under another name: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "image-name: index.json names 'docker.io/lanternfish/daemon:other', not"
amd; export FAKE_SAVE_TWO=1; rel --platform linux/amd64 --image-archive --tag "lanternfish/daemon:$DV-amd64"
check "archive with a second image: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "image-name: index.json does not hold exactly one image"

# --- release.sh: the published archive loads as lanternfish/daemon:<version> --
# Whichever local tag the build took (a foreign or CI build's -<arch>, a
# --tag of the native one), the archive a site loads names exactly the
# image the quick start runs, lanternfish/daemon:<version>, in every place
# a loader reads a name: manifest.json (classic store), index.json
# (containerd store) and repositories (classic save). The local tags are
# not moved to make it so.
qs_load() { # ARCHIVE_DIR STORE: quickstart.sh's own load_archive, docker stubbed
  # The stub loads like the engine: the classic store takes manifest.json's
  # RepoTags, the containerd store index.json's name annotations.
  (
    eval "$(sed -n '/^host_arch() {$/,/^}$/p; /^load_archive() {$/,/^}$/p' "$ROOT/ops/quickstart/quickstart.sh")"
    die() { echo "quickstart.sh: $*"; exit 1; }
    say() { echo "$*"; }
    IMAGE="lanternfish/daemon:$DV" LF_IMAGE_DIR="$1" STORE="$2" LOADED="$TMP/qs-loaded"
    rm -f "$LOADED"
    docker() {
      case "$1" in
        info) echo "${QS_ARCH:-x86_64}" ;;
        load) python3 -I -c 'import json, sys, tarfile
t = tarfile.open(sys.argv[1])
if sys.argv[2] == "classic":
    names = [n for e in json.load(t.extractfile("manifest.json")) for n in e.get("RepoTags") or []]
else:
    names = [e["annotations"]["io.containerd.image.name"].replace("docker.io/", "", 1) for e in json.load(t.extractfile("index.json"))["manifests"]]
print("\n".join(names))' "$3" "$STORE" >"$LOADED" ;;
        image) [ -f "$LOADED" ] && grep -qxF "$3" "$LOADED" ;;
      esac
    }
    load_archive && echo "loaded as $IMAGE"
  ) 2>&1
}
amd; rel --platform linux/amd64 --image-archive --tag "lanternfish/daemon:$DV-amd64"
A="$TMP/out/lanternfish-daemon-$DV-amd64.tar.gz"
out="$(python3 -I "$ROOT/ops/release/archive-facts.py" "$A" "lanternfish/daemon:$DV" "$TMP/head" 2>&1; echo "exit $?")"
check "foreign archive: it loads as lanternfish/daemon:$DV, the quick start's name" 0 0 "$(echo $out)" "^name lanternfish/daemon:$DV platform linux/amd64 exit 0\$"
for st in containerd classic; do
  rm -rf "$TMP/qs"; mkdir -p "$TMP/qs"; cp "$A" "$TMP/out/IMAGE-SHA256SUMS" "$TMP/qs/"
  out="$(qs_load "$TMP/qs" "$st")"
  check "foreign archive: quickstart.sh's loader takes it as lanternfish/daemon:$DV ($st store)" 0 0 "$out" "^loaded as lanternfish/daemon:$DV\$"
done
check "foreign archive: the local tag is still only the -amd64 one" 0 0 "$(grep -o -- ' -t [^ ]*' "$FAKE_LOG" | sort -u)" "^ -t lanternfish/daemon:$DV-amd64\$"
amd; export FAKE_SAVE_STORE=classic; rel --platform linux/amd64 --image-archive --tag "lanternfish/daemon:$DV-amd64"
out="$(tar -xzOf "$TMP/out/lanternfish-daemon-$DV-amd64.tar.gz" repositories 2>&1)"
check "foreign archive, classic store: repositories names lanternfish/daemon:$DV" 0 0 "$out" "^{\"lanternfish/daemon\":{\"$DV\":\"[0-9a-f]\{64\}\"}}\$"
arm; rel --image-archive --tag lanternfish/daemon:mine-arm64
out="$(python3 -I "$ROOT/ops/release/archive-facts.py" "$TMP/out/lanternfish-daemon-$DV-arm64.tar.gz" "lanternfish/daemon:$DV" "$TMP/head" 2>&1; echo "exit $?")"
check "native archive with --tag: it loads as lanternfish/daemon:$DV too" 0 0 "$(echo $out)" "exit 0\$"
lacks "native archive with --tag: lanternfish/daemon:$DV is not tagged locally" "$(cat "$FAKE_LOG")" "-t lanternfish/daemon:$DV"

# --- image-name.py: the rename in the file ----------------------------------
IN="$ROOT/ops/release/image-name.py"
elf "$TMP/d64" amd64
for st in containerd classic; do
  python3 -I "$FAKESAVE" lanternfish/daemon:v-amd64 amd64 "$TMP/d64" "" "$st" >"$TMP/in.tar"
  python3 -I "$IN" lanternfish/daemon:v-amd64 lanternfish/daemon:v <"$TMP/in.tar" >"$TMP/n1.tar"; rc=$?
  python3 -I "$IN" lanternfish/daemon:v-amd64 lanternfish/daemon:v <"$TMP/in.tar" >"$TMP/n2.tar"
  check "image-name ($st): renamed" 0 "$rc" "$(python3 -I "$AF0" "$TMP/n1.tar" lanternfish/daemon:v "$TMP/head" 2>&1)" "^name lanternfish/daemon:v\$"
  truth "image-name ($st): the same input gives the same bytes" "$(cmp -s "$TMP/n1.tar" "$TMP/n2.tar"; echo $?)"
  out="$(python3 -I - "$TMP/in.tar" "$TMP/n1.tar" <<'EOF'
import sys, tarfile
a, b = tarfile.open(sys.argv[1]), tarfile.open(sys.argv[2])
names = [m.name for m in a.getmembers()]
print("order", names == [m.name for m in b.getmembers()])
print("changed", " ".join(m.name for m in a.getmembers() if m.isfile() and a.extractfile(m).read() != b.extractfile(m.name).read()))
EOF
)"
  want="index.json manifest.json"; [ "$st" = classic ] && want="index.json manifest.json repositories"
  check "image-name ($st): the members in order, only the name files changed" 0 0 "$(echo $out)" "^order True changed $want\$"
done
python3 -I "$FAKESAVE" lanternfish/daemon:v-amd64 amd64 "$TMP/d64" "" classic >"$TMP/in.tar"
tweak() { # PYTHON-EXPR over the member list m (name, data): in.tar -> tw.tar
  python3 -I - "$TMP/in.tar" "$TMP/tw.tar" "$1" <<'EOF'
import io, sys, tarfile
a = tarfile.open(sys.argv[1])
m = [(x.name, a.extractfile(x).read() if x.isfile() else None) for x in a.getmembers()]
exec(sys.argv[3])
with tarfile.open(sys.argv[2], "w") as o:
    for n, d in m:
        i = tarfile.TarInfo(n)
        if d is None:
            i.type = tarfile.DIRTYPE; o.addfile(i)
        else:
            i.size = len(d); o.addfile(i, io.BytesIO(d))
EOF
}
nm() { # NAME EXPR PATTERN: image-name refuses the tweaked archive
  tweak "$2"
  out="$(python3 -I "$IN" lanternfish/daemon:v-amd64 lanternfish/daemon:v <"$TMP/tw.tar" 2>&1 >/dev/null; echo "exit $?")"
  check "image-name refuses: $1" 0 0 "$(echo $out)" "^image-name: $3.* exit 1\$"
}
nm "an unknown top-level file" 'm.append(("notes.txt", b"lanternfish/daemon:v-amd64"))' "the archive holds 'notes.txt' at its top"
nm "manifest.json twice" 'm.append([x for x in m if x[0] == "manifest.json"][0])' "manifest.json appears twice"
nm "no manifest.json" 'm[:] = [x for x in m if x[0] != "manifest.json"]' "the archive has no manifest.json"
nm "a path with .." 'm.append(("blobs/../x", b""))' "member 'blobs/../x' has a '..'"
nm "manifest.json with a second tag" 'import json; m[:] = [(n, json.dumps([dict(json.loads(d)[0], RepoTags=["lanternfish/daemon:v-amd64", "x/y:z"])]).encode() if n == "manifest.json" else d) for n, d in m]' "manifest.json names"
nm "repositories with a second tag" 'import json; m[:] = [(n, json.dumps({"lanternfish/daemon": {"v-amd64": "1", "w": "1"}}).encode() if n == "repositories" else d) for n, d in m]' "repositories does not map exactly"
nm "index.json naming another image" 'm[:] = [(n, d.replace(b"daemon:v-amd64", b"daemon:other") if n == "index.json" else d) for n, d in m]' "index.json names 'docker.io/lanternfish/daemon:other'"
out="$(python3 -I "$IN" lanternfish/daemon:v-amd64 'lanternfish/daemon:v;rm' <"$TMP/in.tar" 2>&1 >/dev/null; echo "exit $?")"
check "image-name refuses: a target that is not a name" 0 0 "$(echo $out)" "is not a repository:tag name.* exit 1\$"
out="$(printf 'not a tar' | python3 -I "$IN" a/b:c a/b:d 2>&1 >/dev/null; echo "exit $?")"
check "image-name refuses: not an archive, in one line" 0 0 "$(echo $out)" "^image-name: unreadable archive: .* exit 1\$"

# --- the quick-start archive -------------------------------------------------
# Every Linux build writes lanternfish-quickstart-<version>.tar.gz
# (quickstart-archive.sh, in the pinned builder); release.sh checks it
# like the other files, and refuses one whose quickstart.sh is not stamped.
arm; rel
check "Linux build: the quick-start archive is in the output, checked" 0 "$(cat "$TMP/rc")" "$(cat "$TMP/o"; ls "$TMP/out")" "lanternfish-quickstart-$DV.tar.gz"
check "Linux build: ... and in SHA256SUMS" 0 0 "$(cat "$TMP/out/SHA256SUMS")" "  lanternfish-quickstart-$DV.tar.gz\$"
arm; rel; rel
check "Linux build: a previous output with the quick-start archive is replaced" 0 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "linux/arm64 checked"
arm; export FAKE_QS=none; rel
check "Linux build without the quick-start archive: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "no lanternfish-quickstart-$DV.tar.gz"
arm; export FAKE_QS=stale; rel
check "Linux build whose quickstart.sh is not stamped: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "quickstart.sh is not stamped"
# quickstart.sh runs from the archive's layout: help, the image it loads,
# and the operator guide beside it.
rm -rf "$TMP/qsx"; mkdir -p "$TMP/qsx"
bash "$ROOT/ops/release/quickstart-archive.sh" --stage "$ROOT" "$TMP/qsx" "$VER"
QD="$TMP/qsx/lanternfish-quickstart-$VER"
check "staged quick start: the files of the archive, with their modes" 0 0 "$(python3 -I -c 'import os, sys; d = sys.argv[1]; print(" ".join("%s:%o" % (f, os.stat(os.path.join(d, f)).st_mode & 0o7777) for f in sorted(os.listdir(d))))' "$QD")" \
  "^LICENSE:644 NOTICE:644 compose.deploy.yaml:644 compose.repos.yaml:644 compose.team.yaml:644 compose.v6.yaml:644 compose.yaml:644 operator-guide.md:644 quickstart.sh:755\$"
out="$(cd "$TMP" && HOME="$TMP/qshome" bash "$QD/quickstart.sh" --help 2>&1)"
check "staged quick start: --help" 0 $? "$out" "quickstart.sh up --repos DIR"
out="$(cd "$TMP" && HOME="$TMP/qshome" bash "$QD/quickstart.sh" up --url https://u:p@example.test/r.git 2>&1)"
check "staged quick start: a refusal names the guide beside the script" 1 $? "$out" "($QD/operator-guide.md §1.5)"
out="$(HERE="$QD"; die() { echo "die: $*"; }; eval "$(grep '^LF_VERSION_DEFAULT=' "$QD/quickstart.sh")"; eval "$(sed -n '/^default_image() {$/,/^}$/p' "$QD/quickstart.sh")"; default_image 2>&1)"
check "staged quick start: the image it loads is lanternfish/daemon:$VER" 0 0 "$out" "^lanternfish/daemon:$VER\$"
out="$(bash "$ROOT/ops/release/quickstart-archive.sh" --stage "$ROOT" "$TMP/qsx" "1.2" 2>&1)"
check "quickstart-archive.sh: a malformed version is refused" 1 $? "$out" "VERSION must be"
out="$(bash "$ROOT/ops/release/quickstart-archive.sh" "$ROOT" "$TMP/qsx" "$VER" 1700000000 2>&1)"
rc=$?; if tar --version 2>/dev/null | sed -n 1p | grep '^tar (GNU tar) ' >/dev/null; then
  check "quickstart-archive.sh: written with GNU tar" 0 "$rc" "$(ls "$TMP/qsx")" "lanternfish-quickstart-$VER.tar.gz"
else
  check "quickstart-archive.sh: another tar is refused, not used" 1 "$rc" "$out" "needs GNU tar"
fi
check "build-inner.sh writes the quick-start archive into SHA256SUMS and BUILDINFO" 0 0 \
  "$(grep -c 'quickstart-archive.sh /src /out\|"${QNAME}" lanternfish-daemon\|"quickstart": $(filejson "${QNAME}")' "$ROOT/ops/release/build-inner.sh")" "^3\$"

# Every script that builds ops/release/Dockerfile passes one LF_VERSION
# that quickstart-archive.sh takes: the build runs it after the whole
# compile, so a refused version (the smokes' "smoke", R171) fails late.
# A literal is staged as it is; a $LF_VERSION or $VERSION is evaluated
# from its script's one unindented `LF_VERSION=` or `VERSION=` line, run in the
# checkout. release.sh may add -dirty, so that form is staged too. An
# image built without the argument stops at build-inner.sh's first line.
# A builder names the Dockerfile with -f or --file (a space or =), plain,
# from ./ or under a variable ($ROOT/...).
BUILDS_DF='(-f|--file)(=|[[:space:]]+)["'"'"']?(\./|\$\{?[A-Za-z_][A-Za-z0-9_]*\}?/)?ops/release/Dockerfile'
for l in 'docker build -f ops/release/Dockerfile .' 'docker build --file ops/release/Dockerfile .' \
  'docker build -f ./ops/release/Dockerfile .' 'docker build --file=ops/release/Dockerfile .' \
  'docker build -f "$ROOT/ops/release/Dockerfile" .'; do
  check "the builder finder sees: $l" 0 0 "$(grep -cE -e "$BUILDS_DF" <<<"$l" || true)" "^1\$"
done
check "the builder finder passes over another Dockerfile" 0 0 \
  "$(grep -cE -e "$BUILDS_DF" <<<'docker build -f ops/release/runtime.Dockerfile .' || true)" "^0\$"
found=""
while IFS= read -r f; do
  rel="${f#"$ROOT"/}" found="$found $rel"
  vals="$(sed -n 's/.*--build-arg "\{0,1\}LF_VERSION=\([^" ]*\).*/\1/p' "$f")"
  check "$rel: one LF_VERSION build argument" 0 0 "$(grep -c . <<<"$vals")" "^1\$"
  case "$vals" in
    '$LF_VERSION'|'${LF_VERSION}'|'$VERSION'|'${VERSION}')
      var="${vals//[\$\{\}]/}"
      line="$(grep -E "^$var=" "$f")"
      check "$rel: one $var= line" 0 0 "$(grep -c . <<<"$line")" "^1\$"
      vals="$(cd "$ROOT" && bash -c "set -eu; $line; printf '%s\n' \"\$$var\"" 2>&1)" ;;
  esac
  for v in $(printf '%s\n' "$vals" "${vals%-dirty}-dirty" | sort -u); do
    rm -rf "$TMP/lfv"; mkdir -p "$TMP/lfv"
    out="$(bash "$ROOT/ops/release/quickstart-archive.sh" --stage "$ROOT" "$TMP/lfv" "$v" 2>&1)"
    check "$rel: LF_VERSION $v is one the archive step takes" 0 $? "$out" ""
  done
done < <(grep -rlIE --exclude=release-test.sh -e "$BUILDS_DF" "$ROOT/ops" "$ROOT/scripts" "$ROOT/docs" "$ROOT/.github" | sort)
check "the Dockerfile's builders were found (release.sh, both smokes, the documented build)" 0 0 "$found " \
  " ops/quickstart/smoke.sh ops/release/Dockerfile ops/release/smoke.sh .*scripts/release.sh "
check "build-inner.sh refuses an empty LF_VERSION before the compile" 0 0 \
  "$(sed -n '1,/^cargo /p' "$ROOT/ops/release/build-inner.sh" | grep -c '"${LF_VERSION:?}"')" "^1\$"

# --- archive-facts.py on crafted archives (S-M1, L-a) -------------------------
# mkarch.py OUT SPEC: SPEC is JSON {"images": [{"tags", "arch", "layers":
# [[[name, kind, arg], ...], ...]}], "gzip_layers", "bad_config"}; kind is
# file (arg: amd64, arm64 or text), dir, sym (arg: target).
cat >"$TMP/mkarch.py" <<'EOF'
import gzip, hashlib, io, json, sys, tarfile
ELF = {"amd64": b"\x7fELF\x02\x01\x01" + b"\0" * 9 + b"\x02\x00\x3e\x00",
       "arm64": b"\x7fELF\x02\x01\x01" + b"\0" * 9 + b"\x02\x00\xb7\x00"}
spec = json.loads(sys.argv[2])
def add(t, name, data=None, kind="file", target=""):
    i = tarfile.TarInfo(name)
    if kind == "dir": i.type = tarfile.DIRTYPE
    elif kind == "sym": i.type = tarfile.SYMTYPE; i.linkname = target
    else: i.size = len(data)
    t.addfile(i, io.BytesIO(data) if kind == "file" else None)
# "oci": blobs named by digest, an OCI manifest per image and index.json
# naming each image ("index_names" overrides the names written there,
# "index_ref" the ref.name annotation, "index_config" points the OCI
# manifest at another config); "repositories": that file, as given.
oci = spec.get("oci")
def bname(prefix, data):
    return "blobs/sha256/" + hashlib.sha256(data).hexdigest() if oci else prefix
manifest, index = [], []
with tarfile.open(sys.argv[1], "w") as out:
    for n, im in enumerate(spec["images"]):
        cfg = b"{not json" if spec.get("bad_config") else json.dumps({"os": "linux", "architecture": im["arch"]}).encode()
        cname = bname("blobs/cfg%d" % n, cfg)
        add(out, cname, cfg)
        layers = []
        for m, entries in enumerate(im["layers"]):
            b = io.BytesIO()
            with tarfile.open(fileobj=b, mode="w") as lt:
                for name, kind, arg in entries:
                    add(lt, name, ELF.get(arg, arg.encode()), kind, arg)
            data = gzip.compress(b.getvalue()) if spec.get("gzip_layers") else b.getvalue()
            lname = bname("blobs/l%d_%d" % (n, m), data)
            add(out, lname, data)
            layers.append(lname)
        manifest.append({"Config": cname, "RepoTags": im["tags"], "Layers": layers})
        if oci:
            other = spec.get("index_config")
            if other:
                cdata = json.dumps({"os": "linux", "architecture": other}).encode()
                cdig = hashlib.sha256(cdata).hexdigest()
                add(out, "blobs/sha256/" + cdig, cdata)
            else:
                cdig = cname.rsplit("/", 1)[1]
            mdata = json.dumps({"schemaVersion": 2, "config": {"digest": "sha256:" + cdig},
                                "layers": [{"digest": "sha256:" + l.rsplit("/", 1)[1]} for l in layers]}).encode()
            mdig = hashlib.sha256(mdata).hexdigest()
            add(out, "blobs/sha256/" + mdig, mdata)
            for t in spec.get("index_names", im["tags"]):
                a = {"io.containerd.image.name": "docker.io/" + t,
                     "org.opencontainers.image.ref.name": spec.get("index_ref", t.rsplit(":", 1)[1])}
                index.append({"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": "sha256:" + mdig,
                              "size": len(mdata), "annotations": a})
    add(out, "manifest.json", json.dumps(manifest).encode())
    if spec.get("dup_manifest"):
        add(out, "manifest.json", json.dumps(manifest).encode())
    if oci:
        add(out, "index.json", json.dumps({"schemaVersion": 2, "manifests": index}).encode())
    if "repositories" in spec:
        add(out, "repositories", json.dumps(spec["repositories"]).encode())
EOF
AF="$ROOT/ops/release/archive-facts.py"
D='"usr/local/bin/lanternfish-daemon"'
af() { # NAME SPEC [python]: archive-facts on a crafted archive; prints its output and the binary's arch
  rm -f "$TMP/a.tar" "$TMP/a.head"
  python3 -I "$TMP/mkarch.py" "$TMP/a.tar" "$2" || { echo "mkarch failed"; return; }
  "${3:-python3}" -I "$AF" "$TMP/a.tar" "$1" "$TMP/a.head" 2>&1; echo "exit $?"
  [ -s "$TMP/a.head" ] && echo "elf $(bash "$ROOT/ops/release/elf-arch.sh" "$TMP/a.head")"
}
T=lanternfish/daemon:x-amd64
img() { printf '{"tags":["%s"],"arch":"%s","layers":%s}' "$1" "$2" "$3"; }
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"amd64\"]]]")]}")"
check "archive-facts: one image: its name, platform and binary" 0 0 "$(echo $out)" "^name $T platform linux/amd64 exit 0 elf amd64\$"
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"amd64\"]]]")]}" /usr/bin/python3)"
check "archive-facts: the same under the system python" 0 0 "$(echo $out)" "^name $T platform linux/amd64 exit 0 elf amd64\$"
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"arm64\"]]]"),$(img other/x:y arm64 "[[[$D,\"file\",\"amd64\"]]]")]}")"
check "archive-facts: the review's two-image archive is refused" 0 0 "$out" "holds 2 images ($T, other/x:y), not one"
check "archive-facts: ... with no facts and no binary" 0 0 "$(echo $out)" "exit 1\$"
out="$(af "$T" "{\"images\":[$(img other/x:y amd64 "[[[$D,\"file\",\"amd64\"]]]")]}")"
check "archive-facts: one image under another name: refused" 0 0 "$out" "does not load as $T (it is other/x:y)"
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"arm64\"]],[[$D,\"file\",\"amd64\"]]]")]}")"
check "archive-facts: a later layer's copy is the one read" 0 0 "$(echo $out)" "exit 0 elf amd64\$"
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"amd64\"]],[[\"usr/local/bin/.wh.lanternfish-daemon\",\"file\",\"\"]]]")]}")"
check "archive-facts: a whiteout in a later layer: no binary, refused" 0 0 "$(echo $out)" "deleted by a later layer).* exit 1\$"
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"amd64\"]],[[\"usr/local/.wh.bin\",\"file\",\"\"]]]")]}")"
check "archive-facts: a whiteout of a directory above it: refused" 0 0 "$(echo $out)" "deleted by a later layer).* exit 1\$"
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"amd64\"]],[[\"usr/local/bin/.wh..wh..opq\",\"file\",\"\"]]]")]}")"
check "archive-facts: an opaque directory hides the lower copy: refused" 0 0 "$(echo $out)" "deleted by a later layer).* exit 1\$"
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"arm64\"]],[[\"usr/local/bin/.wh..wh..opq\",\"file\",\"\"],[$D,\"file\",\"amd64\"]]]")]}")"
check "archive-facts: an opaque directory with its own copy: that copy" 0 0 "$(echo $out)" "exit 0 elf amd64\$"
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[\"usr/local/bin/real\",\"file\",\"amd64\"],[$D,\"sym\",\"real\"]]]")]}")"
check "archive-facts: the daemon as a link: cannot tell, refused" 0 0 "$(echo $out)" "not a regular file.* exit 1\$"
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"amd64\"]],[[\"usr/local/bin\",\"sym\",\"/opt\"]]]")]}")"
check "archive-facts: a directory above it made a link: refused" 0 0 "$(echo $out)" "usr/local/bin is not a directory.* exit 1\$"
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"amd64\"],[\"usr/local/bin/.wh.lanternfish-daemon\",\"file\",\"\"]]]")]}")"
check "archive-facts: one layer deleting and holding it: refused" 0 0 "$(echo $out)" "both deletes and holds.* exit 1\$"
out="$(af "$T" "{\"gzip_layers\":true,\"images\":[$(img "$T" arm64 "[[[$D,\"file\",\"arm64\"]]]")]}")"
check "archive-facts: gzip layers are read" 0 0 "$(echo $out)" "platform linux/arm64 exit 0 elf arm64\$"
out="$(af "$T" "{\"bad_config\":true,\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"amd64\"]]]")]}")"
check "archive-facts: a config that is not JSON: one line" 0 0 "$(echo $out)" "^archive-facts: config blob 'blobs/cfg0' is not JSON: .* exit 1\$"
lacks "archive-facts: ... never a traceback" "$out" "Traceback"
# L-1: member names are normalised; a ".." is refused.
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[\"./usr//local/./bin/lanternfish-daemon\",\"file\",\"amd64\"]]]")]}")"
check "archive-facts: a member name spelled ./usr//local/./bin is the daemon" 0 0 "$(echo $out)" "exit 0 elf amd64\$"
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"amd64\"]],[[\"usr/local/../local/bin/lanternfish-daemon\",\"file\",\"arm64\"]]]")]}")"
check "archive-facts: a member path with .. is refused" 0 0 "$(echo $out)" "has a '..' in its path.* exit 1\$"
# L-2: duplicates are refused, not resolved by guess.
out="$(af "$T" "{\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"amd64\"],[$D,\"file\",\"arm64\"]]]")]}")"
check "archive-facts: the daemon twice in one layer is refused" 0 0 "$(echo $out)" "appears twice in one layer.* exit 1\$"
out="$(af "$T" "{\"dup_manifest\":true,\"images\":[$(img "$T" amd64 "[[[$D,\"file\",\"amd64\"]]]")]}")"
check "archive-facts: manifest.json twice in the archive is refused" 0 0 "$(echo $out)" "manifest 'manifest.json' appears 2 times.* exit 1\$"
# The archive names exactly NAME, in every place a loader reads a name.
DT="[[[$D,\"file\",\"amd64\"]]]"
out="$(af "$T" "{\"images\":[{\"tags\":[\"$T\",\"lanternfish/daemon:extra\"],\"arch\":\"amd64\",\"layers\":$DT}]}")"
check "archive-facts: a second tag on the image is refused" 0 0 "$(echo $out)" "not exactly $T.* exit 1\$"
out="$(af "$T" "{\"oci\":true,\"images\":[$(img "$T" amd64 "$DT")]}")"
check "archive-facts: manifest.json and index.json agreeing: accepted" 0 0 "$(echo $out)" "^name $T platform linux/amd64 exit 0 elf amd64\$"
out="$(af "$T" "{\"oci\":true,\"index_names\":[\"$T-amd64\"],\"images\":[$(img "$T" amd64 "$DT")]}")"
check "archive-facts: index.json naming another tag is refused (containerd store)" 0 0 "$(echo $out)" "index.json names docker.io/$T-amd64.* exit 1\$"
out="$(af "$T" "{\"oci\":true,\"index_names\":[\"$T\",\"other/x:y\"],\"images\":[$(img "$T" amd64 "$DT")]}")"
check "archive-facts: index.json with two entries is refused" 0 0 "$(echo $out)" "index.json lists 2 images.* exit 1\$"
out="$(af "$T" "{\"oci\":true,\"index_ref\":\"latest\",\"images\":[$(img "$T" amd64 "$DT")]}")"
check "archive-facts: an index.json ref.name of another tag is refused" 0 0 "$(echo $out)" "ref.name.* exit 1\$"
out="$(af "$T" "{\"oci\":true,\"index_config\":\"arm64\",\"images\":[$(img "$T" amd64 "$DT")]}")"
check "archive-facts: index.json leading to another config is refused" 0 0 "$(echo $out)" "not manifest.json's.* exit 1\$"
out="$(af "$T" "{\"repositories\":{\"lanternfish/daemon\":{\"x-amd64\":\"00\",\"x-arm64\":\"00\"}},\"images\":[$(img "$T" amd64 "$DT")]}")"
check "archive-facts: repositories naming another tag is refused (classic save)" 0 0 "$(echo $out)" "repositories names.* exit 1\$"
out="$(af "$T" "{\"repositories\":{\"lanternfish/daemon\":{\"x-amd64\":\"00\"}},\"images\":[$(img "$T" amd64 "$DT")]}")"
check "archive-facts: repositories naming exactly NAME is accepted" 0 0 "$(echo $out)" "exit 0 elf amd64\$"
printf 'not a tar at all' >"$TMP/junk"
out="$(python3 -I "$AF" "$TMP/junk" "$T" "$TMP/a.head" 2>&1; echo "exit $?")"
check "archive-facts: not an archive: one line" 0 0 "$(echo $out)" "^archive-facts: .* exit 1\$"
lacks "archive-facts: ... never a traceback" "$out" "Traceback"

# --- release.sh: DIR.partial (M2) -------------------------------------------
arm; rel
check "a passing build: DIR in place, no DIR.partial" 0 "$(cat "$TMP/rc")" "$(ls -A "$TMP/out" | tr '\n' ' '; ls -d "$TMP/out.partial" 2>&1)" "^BUILDINFO.json SHA256SUMS lanternfish lanternfish-$DV-aarch64-unknown-linux-gnu.tar.gz lanternfish-client-$DV-aarch64-unknown-linux-musl.tar.gz lanternfish-daemon lanternfish-quickstart-$DV.tar.gz lfrg .*No such file"
arm; rel --image-archive
check "native archive: the files as before, and the client (R127)" 0 "$(cat "$TMP/rc")" "$(ls -A "$TMP/out" | tr '\n' ' ')" "^BUILDINFO.json IMAGE-SHA256SUMS SHA256SUMS lanternfish lanternfish-$DV-aarch64-unknown-linux-gnu.tar.gz lanternfish-client-$DV-aarch64-unknown-linux-musl.tar.gz lanternfish-daemon lanternfish-daemon-$DV-arm64.tar.gz lanternfish-quickstart-$DV.tar.gz lfrg \$"
amd; export FAKE_ELF=arm64; rel --platform linux/amd64
check "ARCH MISMATCH leaves no DIR" 1 "$(cat "$TMP/rc")" "$(ls -d "$TMP/out" 2>&1)" "No such file"
check "ARCH MISMATCH leaves DIR.partial, said so" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o"; ls -d "$TMP/out.partial")" "no release: what this run made is in .*out.partial"
arm; export FAKE_DEAD_AFTER=2; rel
check "docker gone mid-build leaves no DIR" 1 "$(cat "$TMP/rc")" "$(ls -d "$TMP/out" 2>&1)" "No such file"
arm; rel; mkdir -p "$TMP/out.partial"; : >"$TMP/out.partial/.release-partial"
arm; bash "$ROOT/scripts/release.sh" --allow-dirty --out "$TMP/out" >"$TMP/o" 2>&1
check "a rerun replaces DIR and removes the old DIR.partial" 0 $? "$(ls -A "$TMP/out" | head -1; ls -d "$TMP/out.partial" 2>&1)" "No such file"

# --- release.sh: --out guards (M3), in a scratch repository -------------------
S="$TMP/scratch/repo"
mkdir -p "$S/scripts" "$S/ops/release"
cp "$ROOT/scripts/release.sh" "$S/scripts/"
cp "$ROOT/ops/release/elf-arch.sh" "$ROOT/ops/release/archive-facts.py" "$ROOT/ops/release/image-name.py" "$ROOT/ops/release/manifest.py" "$ROOT/ops/release/builder.digest" "$ROOT/ops/release/runtime.digest" "$S/ops/release/"
cp "$ROOT/Cargo.toml" "$S/"
# Its git runs no hook, signs nothing and reads none of the caller's
# configuration (L-6): its own HOME and XDG_CONFIG_HOME, no system file.
mkdir -p "$TMP/scratch-home"
sgit() { HOME="$TMP/scratch-home" XDG_CONFIG_HOME="$TMP/scratch-home/.config" GIT_CONFIG_NOSYSTEM=1 \
  git -c core.hooksPath=/dev/null -c commit.gpgsign=false -c init.templateDir= -C "$S" "$@"; }
sgit init -q
# The scratch commit goes into the scratch repository and nowhere else.
[ "$(sgit rev-parse --show-toplevel)" = "$S" ] || { echo "release-test.sh: ABORT: $S is not its own repository"; exit 2; }
sgit add -A && sgit -c user.name=t -c user.email=t@example.test commit -q -m s
srel() { # OUT [env...]: release.sh of the scratch repository
  : >"$FAKE_LOG"
  bash "$S/scripts/release.sh" --allow-dirty --out "$1" >"$TMP/o" 2>&1
  echo $? >"$TMP/rc"
}
guard() { # NAME OUT PATTERN: refused with exit 2, nothing built, the canary kept
  srel "$2"
  check "--out guard: $1" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "$3"
  lacks "--out guard: $1: nothing built" "$(cat "$FAKE_LOG")" "buildx"
}
arm
echo keep >"$S/BUILDINFO.json"; echo keep >"$TMP/scratch/BUILDINFO.json"
guard "the repository" "$S" "is the root, the home directory or the repository"
check "--out guard: the repository is untouched" 0 0 "$(ls "$S")" "Cargo.toml"
guard "the repository, relative" "." "is the root, the home directory or the repository"
guard "an ancestor of the repository" "$TMP/scratch" "holds the repository"
guard "the root" "/" "it is the root"
guard "the root, spelled //" "//" "it is the root"
mkdir -p "$TMP/home"; echo keep >"$TMP/home/BUILDINFO.json"
HOME="$TMP/home" srel "$TMP/home"
check "--out guard: the home directory" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "is the root, the home directory or the repository"
check "--out guard: the home directory is untouched" 0 0 "$(cat "$TMP/home/BUILDINFO.json")" "^keep\$"
mkdir -p "$TMP/precious"; echo keep >"$TMP/precious/notes.txt"
guard "a non-empty directory that is not a release" "$TMP/precious" "not a previous release output"
check "--out guard: its files are kept" 0 0 "$(cat "$TMP/precious/notes.txt")" "^keep\$"
ln -s "$TMP/precious" "$TMP/link"
guard "a link" "$TMP/link" "is a link"
echo x >"$TMP/afile"
guard "a file" "$TMP/afile" "is not a directory"
guard "a name ending in a newline" "$TMP/precious
" "holds a newline"
mkdir -p "$TMP/prev"; echo old >"$TMP/prev/BUILDINFO.json"; echo old >"$TMP/prev/stale"
guard "a previous output holding a file a release does not make" "$TMP/prev" "holds what a release does not make: stale"
check "--out guard: ... all of it kept" 0 0 "$(ls "$TMP/prev" | tr '\n' ' ')" "^BUILDINFO.json stale \$"
mkdir -p "$TMP/prev/sub"; rm -f "$TMP/prev/stale"
guard "a previous output holding a directory" "$TMP/prev" "holds what a release does not make: sub"
rm -rf "$TMP/prev"; mkdir -p "$TMP/prev"
for f in lanternfish-evil.tar.gz "lanternfish-$VER-x86_64-unknown-linux-gnu.tar.gz" "lanternfish-daemon-$VER-amd64.tar.gz" lanternfish-daemon-0.0.1-arm64.tar.gz.tmp; do
  rm -rf "$TMP/prev"; mkdir -p "$TMP/prev"; echo old >"$TMP/prev/BUILDINFO.json"; echo old >"$TMP/prev/$f"
  guard "a lookalike release name ($f)" "$TMP/prev" "holds what a release does not make: $f"
done
rm -rf "$TMP/prev"; mkdir -p "$TMP/prev"
for f in BUILDINFO.json SHA256SUMS IMAGE-SHA256SUMS lanternfish lanternfish-daemon "lanternfish-$VER-aarch64-unknown-linux-gnu.tar.gz" "lanternfish-daemon-$VER-arm64.tar.gz" "lanternfish-daemon-$VER-dirty-arm64.tar.gz.tmp" provenance.json sbom.spdx.json; do echo old >"$TMP/prev/$f"; done
srel "$TMP/prev"
check "--out: a previous release output is replaced" 0 "$(cat "$TMP/rc")" "$(ls "$TMP/prev" | tr '\n' ' ')" "^BUILDINFO.json SHA256SUMS lanternfish lanternfish-"
lacks "--out: ... none of its files is left" "$(cat "$TMP/prev"/* 2>/dev/null)" "^old\$"
# A failed run keeps the previous good release (L-b): it is replaced only at the end.
amd; bash "$S/scripts/release.sh" --allow-dirty --platform linux/amd64 --out "$TMP/keep" >"$TMP/o" 2>&1
amd; export FAKE_ELF=arm64; bash "$S/scripts/release.sh" --allow-dirty --platform linux/amd64 --out "$TMP/keep" >"$TMP/o" 2>&1
check "--out: a failed run keeps the previous release" 1 $? "$(cat "$TMP/keep/BUILDINFO.json")" '"target": "x86_64-unknown-linux-gnu"'
check "--out: ... and its own work is in DIR.partial" 0 0 "$(ls -A "$TMP/keep.partial")" "^.release-partial\$"
# L-5: another target's release is not this run's to replace.
arm; srel "$TMP/keep"
check "--out: another target's release there is refused, not replaced" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "holds what a release does not make: lanternfish-.*-x86_64-unknown-linux-gnu.tar.gz"
check "--out: ... and kept" 0 0 "$(cat "$TMP/keep/BUILDINFO.json")" '"target": "x86_64-unknown-linux-gnu"'
arm

# --- check_arch and build-inner.sh agree (L5) --------------------------------
check "build-inner.sh writes the target line check_arch reads" 0 0 "$(grep -c '^  "target": "${TARGET}",$' "$ROOT/ops/release/build-inner.sh")" "^1\$"

# --- docker going away ------------------------------------------------------
arm; export FAKE_DEAD_AFTER=0; rel
check "release: docker gone at the start" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "docker went away: .*nothing was built"
arm; export FAKE_DEAD_AFTER=2; rel
check "release: docker goes away during the build" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "docker went away during the build"
lacks "release: a dead build prints no result" "$(cat "$TMP/o")" "checked:"
arm; export FAKE_HANG=1; s0=$SECONDS; LF_RELEASE_PING_S=1 rel
check "release: a stuck daemon stops at the ping limit" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "docker went away"
check "release: a stuck daemon stops promptly" 0 0 "$((SECONDS - s0))" "^[0-9]$"
arm; export FAKE_DEAD_AFTER=0; smoke --image lanternfish/daemon:t
check "smoke: docker gone at the start" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "smoke.sh: docker went away"
arm; export FAKE_DEAD_AFTER=15; smoke --image lanternfish/daemon:t
check "smoke: docker goes away mid-run" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "docker went away"
check "smoke: mid-run, clean-up and guard are skipped and said so" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "clean-up and guard skipped"
lacks "smoke: mid-run, no false guard finding" "$(cat "$TMP/o")" "GUARD"
arm; export FAKE_HANG=1; s0=$SECONDS; LF_SMOKE_PING_S=1 smoke --image lanternfish/daemon:t
check "smoke: a stuck daemon stops at the ping limit" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "docker went away"
check "smoke: a stuck daemon stops promptly" 0 0 "$((SECONDS - s0))" "^[0-9]$"
# The VM goes away while the run waits for its first answer (L3): the
# per-try ping stops it within seconds, not after every try. The stand-in
# curl marks the moment; from then on the stand-in docker fails.
cat >"$TMP/bin/curl" <<'EOF'
#!/usr/bin/env bash
: >"$FAKE_LOG.gone"; exit 7
EOF
chmod +x "$TMP/bin/curl"
sed -i.bak 's|^if \[ -n "\${FAKE_HANG:-}" \]|[ -e "$FAKE_LOG.gone" ] \&\& { echo "Cannot connect" >\&2; exit 1; }\n&|' "$TMP/bin/docker"
arm; rm -f "$FAKE_LOG.gone"; s0=$SECONDS; LF_SMOKE_ANSWER_TRIES=30 LF_SMOKE_PING_S=1 smoke --image lanternfish/daemon:t
check "smoke: docker lost during the answer wait stops" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "docker went away"
check "smoke: ... within seconds, not after 30 tries" 0 0 "$((SECONDS - s0))" "^[0-9]$"
rm -f "$TMP/bin/curl" "$FAKE_LOG.gone"

# --- ops/release/check-static.sh (R127 L1) ----------------------------------
# lfrg must be static. The check fails closed: an objdump that fails or
# does not read an ELF file is a refusal, not a pass. Stand-in objdumps
# print what binutils' objdump -p / -h print.
SO="$TMP/objdump-stubs"; mkdir -p "$SO"; echo lfrg >"$TMP/lfrg-stub"
stub() { # NAME, -p text, -h text, exit
  printf '#!/usr/bin/env bash\ncase "$1" in -p) printf %%s "$P" ;; -h) printf %%s "$H" ;; esac\nexit %s\n' "$4" >"$SO/$1"
  chmod +x "$SO/$1"
  printf 'P=%q\nH=%q\n' "$2" "$3" >"$SO/$1.env"
}
static_run() { out="$(set -a; . "$SO/$1.env"; bash "$ROOT/ops/release/check-static.sh" "$SO/$1" "$TMP/lfrg-stub" 2>&1)"; rc=$?; }
PS=$'\nlfrg:     file format elf64-x86-64\n\nProgram Header:\n    LOAD off    0x0 vaddr 0x0\n   DYNAMIC off  0x1\n\nDynamic Section:\n  FLAGS_1              0x08000000\n'
HS=$'\nlfrg:     file format elf64-x86-64\n\nSections:\nIdx Name          Size\n  0 .text         0001\n'
stub good "$PS" "$HS" 0
stub fails "" "" 1
stub notelf $'objdump: lfrg: file format not recognized\n' "" 0
stub needed "${PS}  NEEDED               libc.so.6"$'\n' "$HS" 0
stub interp $'\nlfrg:     file format elf64-x86-64\n\nProgram Header:\n    PHDR off    0x40\n  INTERP off    0x318\n' "$HS"$'  1 .interp       001c\n' 0
static_run good
check "static check: a static ELF passes" 0 "$rc" "$out" "static"
static_run fails
check "static check: objdump failing is a refusal, not a pass (L1)" 1 "$rc" "$out" "objdump"
static_run notelf
check "static check: objdump not reading an ELF is a refusal (L1)" 1 "$rc" "$out" "ELF"
static_run needed
check "static check: a NEEDED library is refused" 1 "$rc" "$out" "not static"
static_run interp
check "static check: a program interpreter is refused" 1 "$rc" "$out" "not static"
truth_build="$(grep -c 'ops/release/check-static.sh "$OBJDUMP" /out/lfrg' "$ROOT/ops/release/build-inner.sh")"
check "build-inner.sh runs the static check on lfrg" 0 0 "$truth_build" "^1\$"

echo "release-test.sh: $CHECKS checks, $FAILS failed"
[ "$FAILS" -eq 0 ]
