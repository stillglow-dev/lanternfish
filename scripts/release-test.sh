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
#                  second image (other/x:y) in the same archive
# FAKE_RUNNING     a container name `docker inspect` reports as running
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
    dest="" ver=""
    for a in "$@"; do
      case "$a" in
        type=local,dest=*) dest="${a#type=local,dest=}" ;;
        LF_VERSION=*) ver="${a#LF_VERSION=}" ;;
      esac
    done
    if [ -n "$dest" ]; then
      t="${FAKE_TARGET}" tt="${FAKE_TAR_TARGET:-$FAKE_TARGET}"
      printf '{\n  "version": "%s",\n  "target": "%s",\n  "profile": "dist"\n}\n' "$ver" "$t" >"$dest/BUILDINFO.json"
      echo tar >"$dest/lanternfish-$ver-$tt.tar.gz"
      ct="${tt%-gnu}-musl"
      echo tar >"$dest/lanternfish-client-$ver-$ct.tar.gz"
      ELF_OF "$dest/lanternfish-daemon" "$FAKE_ELF"
      ELF_OF "$dest/lanternfish" "$FAKE_ELF"
      ELF_OF "$dest/lfrg" "${FAKE_LFRG_ELF:-$FAKE_ELF}"
      (cd "$dest" && shasum -a 256 "lanternfish-$ver-$tt.tar.gz" "lanternfish-client-$ver-$ct.tar.gz" lanternfish-daemon lanternfish lfrg >SHA256SUMS)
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
    # A docker save archive: manifest.json, a config blob, one layer.
    d="$(mktemp -d)"; mkdir -p "$d/l/usr/local/bin" "$d/a/blobs/sha256"
    ELF_OF "$d/l/usr/local/bin/lanternfish-daemon" "${FAKE_SAVE_ELF:-$FAKE_ELF}"
    tar -C "$d/l" -cf "$d/a/blobs/sha256/layer" usr
    printf '{"os":"linux","architecture":"%s"}' "${FAKE_SAVE_ARCH:-$FAKE_IMAGE_ARCH}" >"$d/a/blobs/sha256/config"
    two=""; [ -z "${FAKE_SAVE_TWO:-}" ] || two=',{"Config":"blobs/sha256/config","RepoTags":["other/x:y"],"Layers":["blobs/sha256/layer"]}'
    printf '[{"Config":"blobs/sha256/config","RepoTags":["%s"],"Layers":["blobs/sha256/layer"]}%s]' "${FAKE_SAVE_NAME:-$2}" "$two" >"$d/a/manifest.json"
    tar -C "$d/a" -cf - manifest.json blobs
    rm -rf "$d"; exit 0 ;;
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
export PATH="$TMP/bin:$PATH" FAKE_LOG="$TMP/log" LC_ALL=C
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
arm() { unset FAKE_LFRG_ELF FAKE_DEAD_AFTER FAKE_HANG FAKE_MAPS FAKE_SAVE_NAME FAKE_SAVE_ARCH FAKE_SAVE_ELF FAKE_SAVE_TWO FAKE_RUNNING; export FAKE_ENGINE=arm64 FAKE_TARGET=aarch64-unknown-linux-gnu FAKE_ELF=arm64 FAKE_IMAGE_ARCH=arm64; unset FAKE_TAR_TARGET; }
amd() { unset FAKE_LFRG_ELF FAKE_DEAD_AFTER FAKE_HANG FAKE_MAPS FAKE_SAVE_NAME FAKE_SAVE_ARCH FAKE_SAVE_ELF FAKE_SAVE_TWO FAKE_RUNNING; export FAKE_ENGINE=arm64 FAKE_TARGET=x86_64-unknown-linux-gnu FAKE_ELF=amd64 FAKE_IMAGE_ARCH=amd64; unset FAKE_TAR_TARGET; }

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

# --- release.sh: foreign tags (H1) ------------------------------------------
COMMIT12="$(git -C "$ROOT" rev-parse HEAD | cut -c1-12)"
for t in "$VER" "$VER-dirty" "$DV-$COMMIT12" "$VER-$COMMIT12" "mine" "$VER-arm64"; do
  amd; rel --platform linux/amd64 --image-archive --tag "lanternfish/daemon:$t"
  check "foreign --tag lanternfish/daemon:$t: refused" 2 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "native release or the quick start uses\|must end in -amd64"
  lacks "foreign --tag lanternfish/daemon:$t: nothing built" "$(cat "$FAKE_LOG")" "buildx"
done
amd; rel --platform linux/amd64 --image-archive --tag "lanternfish/daemon:$DV-amd64"
check "foreign archive: built under the -amd64 tag" 0 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "loads as lanternfish/daemon:$DV-amd64"
check "foreign archive: no local tag but its own" 0 0 "$(grep -o -- ' -t [^ ]*' "$FAKE_LOG" | sort -u)" "^ -t lanternfish/daemon:$DV-amd64\$"
check "foreign archive: the site is told LF_IMAGE" 0 0 "$(cat "$TMP/o")" "LF_IMAGE=lanternfish/daemon:$DV-amd64"
arm; rel --platform linux/arm64/v8
check "--platform linux/arm64/v8 is taken as linux/arm64" 0 "$(cat "$TMP/rc")" "$(cat "$FAKE_LOG")" "--platform linux/arm64 "

# --- release.sh: the archive is read (M1, L9) --------------------------------
amd; export FAKE_SAVE_ARCH=arm64; rel --platform linux/amd64 --image-archive --tag "lanternfish/daemon:$DV-amd64"
check "archive whose config says arm64: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "ARCH MISMATCH: the archive's image is linux/arm64"
amd; export FAKE_SAVE_ELF=arm64; rel --platform linux/amd64 --image-archive --tag "lanternfish/daemon:$DV-amd64"
check "archive whose daemon binary is arm64: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "ARCH MISMATCH: the archive's lanternfish-daemon is arm64"
arm; export FAKE_SAVE_NAME=lanternfish/daemon:other; rel --image-archive
check "archive under another name: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "does not load as lanternfish/daemon:$DV"
amd; export FAKE_SAVE_TWO=1; rel --platform linux/amd64 --image-archive --tag "lanternfish/daemon:$DV-amd64"
check "archive with a second image: refused" 1 "$(cat "$TMP/rc")" "$(cat "$TMP/o")" "holds 2 images (lanternfish/daemon:$DV-amd64, other/x:y), not one"

# --- archive-facts.py on crafted archives (S-M1, L-a) -------------------------
# mkarch.py OUT SPEC: SPEC is JSON {"images": [{"tags", "arch", "layers":
# [[[name, kind, arg], ...], ...]}], "gzip_layers", "bad_config"}; kind is
# file (arg: amd64, arm64 or text), dir, sym (arg: target).
cat >"$TMP/mkarch.py" <<'EOF'
import gzip, io, json, sys, tarfile
ELF = {"amd64": b"\x7fELF\x02\x01\x01" + b"\0" * 9 + b"\x02\x00\x3e\x00",
       "arm64": b"\x7fELF\x02\x01\x01" + b"\0" * 9 + b"\x02\x00\xb7\x00"}
spec = json.loads(sys.argv[2])
def add(t, name, data=None, kind="file", target=""):
    i = tarfile.TarInfo(name)
    if kind == "dir": i.type = tarfile.DIRTYPE
    elif kind == "sym": i.type = tarfile.SYMTYPE; i.linkname = target
    else: i.size = len(data)
    t.addfile(i, io.BytesIO(data) if kind == "file" else None)
manifest = []
with tarfile.open(sys.argv[1], "w") as out:
    for n, im in enumerate(spec["images"]):
        cfg = b"{not json" if spec.get("bad_config") else json.dumps({"os": "linux", "architecture": im["arch"]}).encode()
        add(out, "blobs/cfg%d" % n, cfg)
        layers = []
        for m, entries in enumerate(im["layers"]):
            b = io.BytesIO()
            with tarfile.open(fileobj=b, mode="w") as lt:
                for name, kind, arg in entries:
                    add(lt, name, ELF.get(arg, arg.encode()), kind, arg)
            data = gzip.compress(b.getvalue()) if spec.get("gzip_layers") else b.getvalue()
            add(out, "blobs/l%d_%d" % (n, m), data)
            layers.append("blobs/l%d_%d" % (n, m))
        manifest.append({"Config": "blobs/cfg%d" % n, "RepoTags": im["tags"], "Layers": layers})
    add(out, "manifest.json", json.dumps(manifest).encode())
    if spec.get("dup_manifest"):
        add(out, "manifest.json", json.dumps(manifest).encode())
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
printf 'not a tar at all' >"$TMP/junk"
out="$(python3 -I "$AF" "$TMP/junk" "$T" "$TMP/a.head" 2>&1; echo "exit $?")"
check "archive-facts: not an archive: one line" 0 0 "$(echo $out)" "^archive-facts: .* exit 1\$"
lacks "archive-facts: ... never a traceback" "$out" "Traceback"

# --- release.sh: DIR.partial (M2) -------------------------------------------
arm; rel
check "a passing build: DIR in place, no DIR.partial" 0 "$(cat "$TMP/rc")" "$(ls -A "$TMP/out" | tr '\n' ' '; ls -d "$TMP/out.partial" 2>&1)" "^BUILDINFO.json SHA256SUMS lanternfish lanternfish-$DV-aarch64-unknown-linux-gnu.tar.gz lanternfish-client-$DV-aarch64-unknown-linux-musl.tar.gz lanternfish-daemon lfrg .*No such file"
arm; rel --image-archive
check "native archive: the files as before, and the client (R127)" 0 "$(cat "$TMP/rc")" "$(ls -A "$TMP/out" | tr '\n' ' ')" "^BUILDINFO.json IMAGE-SHA256SUMS SHA256SUMS lanternfish lanternfish-$DV-aarch64-unknown-linux-gnu.tar.gz lanternfish-client-$DV-aarch64-unknown-linux-musl.tar.gz lanternfish-daemon lanternfish-daemon-$DV-arm64.tar.gz lfrg \$"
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
cp "$ROOT/ops/release/elf-arch.sh" "$ROOT/ops/release/archive-facts.py" "$ROOT/ops/release/builder.digest" "$ROOT/ops/release/runtime.digest" "$S/ops/release/"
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
