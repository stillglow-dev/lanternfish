#!/usr/bin/env bash
# Build the lanternfish release files for one platform, locked and in the
# pinned builder (design notes, not published):
#
#   scripts/release.sh [--allow-dirty] [--platform linux/arm64|linux/amd64]
#                      [--image] [--image-archive] [--tag NAME]
#                      [--check-reproducible] [--out DIR]
#   scripts/release.sh [--allow-dirty] --platform darwin/arm64 [--out DIR]
#
# Writes DIR (default dist/<version>/<platform>/):
#   lanternfish-<version>-<target>.tar.gz   binaries, LICENSE, NOTICE,
#                                           THIRD-PARTY-LICENSES.md,
#                                           THIRD-PARTY-LICENSE-TEXTS.txt,
#                                           reference-config.md,
#                                           operator-guide.md, the unit,
#                                           the baked gitconfig, and
#                                           Dockerfile (ops/release/
#                                           runtime.Dockerfile, stamped:
#                                           install.sh --try builds the
#                                           image from this directory)
#   lanternfish-client-<version>-<arch>-unknown-linux-musl.tar.gz
#                                           lanternfish-client-.../bin/lfrg
#                                           (static musl: no glibc floor),
#                                           LICENSE, NOTICE and the third-
#                                           party licences (R127;
#                                           design notes, not published)
#   lanternfish-quickstart-<version>.tar.gz quickstart.sh (stamped with the
#                                           version), its compose files,
#                                           operator-guide.md, LICENSE,
#                                           NOTICE: platform-neutral, the
#                                           same bytes from either Linux
#                                           build (ops/release/
#                                           quickstart-archive.sh)
#   lanternfish-daemon, lanternfish, lfrg   the same binaries, loose
#   SHA256SUMS                              sha256 of the six files above
#   BUILDINFO.json                          commit, SOURCE_DATE_EPOCH,
#                                           toolchain, builder, Cargo.lock
#                                           sha, the daemon's and CLI's glibc
#                                           floor (glibc_floor), lfrg's static
#                                           target (static), each tarball's
#                                           size and sha256 (files; the
#                                           quick-start archive's:
#                                           quickstart)
#   (with --image-archive)
#   lanternfish-daemon-<version>-<arch>.tar.gz  `docker save` of the image,
#                                           gzip, holding it as exactly
#                                           lanternfish/daemon:<version>
#                                           whatever its local tag; the
#                                           asset a site (or the quick
#                                           start's loader) loads; for an
#                                           offline hand-over only, a
#                                           public release has none
#   IMAGE-SHA256SUMS                        its sha256 (the archive is not
#                                           claimed reproducible)
#
# --platform            linux/arm64 or linux/amd64 (linux/arm64/v8,
#                       linux/aarch64 and linux/x86_64 are taken as those;
#                       DIR is then named for the normalised platform)
# --image               also load the runtime image as
#                       lanternfish/daemon:<version> and :<version>-<commit12>
#                       (or as --tag alone)
# --tag NAME            load the image as NAME only (lanternfish/<name>:<tag>)
# --image-archive       --image, then save the image into DIR (above); an
#                       air-gapped site loads it with `docker load -i`
#                       (an offline hand-over: manifest --complete refuses it)
#
# A platform that is not the Docker engine's own ("foreign") needs --tag
# with --image or --image-archive, and the tag must end in -<arch>
# (lanternfish/daemon:<version>-amd64): a foreign image never takes a name
# the native release or the quick start uses (<version>, <version>-dirty,
# <version>-<commit12>), so no local tag of the engine's own image moves.
# Its archive still loads on the site as lanternfish/daemon:<version>:
# the saved file is renamed, never the local image
# (ops/release/image-name.py rewrites the names in manifest.json,
# index.json and repositories and copies every blob unchanged). The same
# holds for a native build with --tag. The image builds carry no
# provenance or SBOM attestation (--provenance=false --sbom=false): a
# containerd store would save it in the archive, naming the local tag
# and the build's times; BUILDINFO.json is the build's record.
# --check-reproducible  build twice with --no-cache and require identical
#                       SHA256SUMS
# --platform darwin/arm64  the client only (lfrg), built natively on an
#                       arm64 Mac with the dist profile by
#                       ops/release/build-darwin.sh: no Docker, no image,
#                       not claimed reproducible (no --check-reproducible);
#                       DIR holds the client tarball, lfrg, SHA256SUMS and
#                       BUILDINFO.json (macos_min, no glibc floor).
#
# The release MANIFEST over several outputs is scripts/release-manifest.sh;
# signing it is scripts/release-sign.sh, with the release maintainer's key.
#
# Docker going away mid-run (a Docker Desktop VM restart): every docker
# step that fails is followed by a ping with a time limit
# (LF_RELEASE_PING_S, default 10 s); if the daemon does not answer the
# script stops with "docker went away". The build itself has no time limit
# of its own: a docker CLI that never returns is not stopped.
#
# The run builds into DIR.partial and renames it DIR only when every check
# has passed, so a failed or interrupted run leaves DIR.partial (never a
# complete-looking DIR); the next run removes it. A previous DIR stays in
# place until the new one is ready: it is checked at the start and swapped
# out only at the end. It must not be the root, the home directory, this
# repository or an ancestor of it, or a link; a non-empty DIR must be a
# previous output (it holds BUILDINFO.json) and hold nothing but the files
# a release makes (BUILDINFO.json, SHA256SUMS, IMAGE-SHA256SUMS, the two
# binaries, the tarballs, and the image and quick-start archives): only
# those names are ever removed, and anything else in it is refused,
# untouched.
#
# Every build is checked against --platform: BUILDINFO.json's target, the
# tarball's triple and the ELF machine of both binaries must all name the
# platform asked for, or the script fails (a base image resolved for the
# wrong platform would otherwise pass unnoticed). A loaded image is
# checked by its metadata (os/architecture); an archive is checked inside:
# exactly one image, under the saved name; that image's platform and the
# ELF machine of its daemon binary as its layers leave it, whiteouts
# applied (ops/release/archive-facts.py), on the final file, after the
# rename. ops/release/smoke.sh reads a loaded image's binary.
#
# Needs Docker with buildx. The only network use is pulling the
# digest-pinned base images and `cargo fetch --locked`; the compile step
# runs with --network=none. A dirty tree is refused unless --allow-dirty,
# which marks the version `-dirty`.
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$ROOT"

ALLOW_DIRTY=0 IMAGE=0 ARCHIVE=0 REPRO=0 PLATFORM="" OUT="" TAG=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --allow-dirty) ALLOW_DIRTY=1 ;;
    --image) IMAGE=1 ;;
    --image-archive) IMAGE=1; ARCHIVE=1 ;;
    --check-reproducible) REPRO=1 ;;
    --platform) PLATFORM="$2"; shift ;;
    --out) OUT="$2"; shift ;;
    --tag) [[ $# -ge 2 ]] || { echo "release.sh: --tag needs a name" >&2; exit 2; }; TAG="$2"; shift ;;
    -h|--help) sed -n '2,/^[^#]/{/^#/p;}' "$0"; exit 0 ;;
    *) echo "release.sh: unknown argument $1" >&2; exit 2 ;;
  esac
  shift
done

DARWIN=0
case "$PLATFORM" in
  "") ;;
  linux/arm64|linux/arm64/v8|linux/aarch64) PLATFORM=linux/arm64 ;;
  linux/amd64|linux/x86_64) PLATFORM=linux/amd64 ;;
  darwin/arm64|darwin/aarch64) PLATFORM=darwin/arm64; DARWIN=1 ;;
  *) echo "release.sh: --platform must be linux/arm64, linux/amd64 or darwin/arm64, not $PLATFORM" >&2; exit 2 ;;
esac
if [[ "$DARWIN" == 1 ]]; then
  [[ "$IMAGE" == 0 && "$REPRO" == 0 && -z "$TAG" ]] ||
    { echo "release.sh: --platform darwin/arm64 builds the client only: no --image, --image-archive, --tag or --check-reproducible" >&2; exit 2; }
  [[ "$(uname -s)/$(uname -m)" == Darwin/arm64 ]] ||
    { echo "release.sh: --platform darwin/arm64 is built natively, on an arm64 Mac (this is $(uname -s)/$(uname -m))" >&2; exit 2; }
fi
if [[ -n "$TAG" ]]; then
  [[ "$IMAGE" == 1 ]] || { echo "release.sh: --tag names the loaded image; pass --image or --image-archive" >&2; exit 2; }
  [[ "$TAG" =~ ^lanternfish/[a-z0-9][a-z0-9._-]*:[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$ ]] ||
    { echo "release.sh: --tag must be lanternfish/<name>:<tag>, not $TAG" >&2; exit 2; }
fi

PING_S="${LF_RELEASE_PING_S:-10}"
[[ "$PING_S" =~ ^[1-9][0-9]{0,3}$ ]] || { echo "release.sh: LF_RELEASE_PING_S must be 1 to 9999" >&2; exit 2; }
# alive: the Docker daemon answers within PING_S seconds.
alive() {
  local pid n=0
  docker version --format '{{.Server.Version}}' >/dev/null 2>&1 &
  pid=$!
  while kill -0 "$pid" 2>/dev/null; do
    if [[ $n -ge $((PING_S * 4)) ]]; then
      kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
      return 1
    fi
    sleep 0.25; n=$((n + 1))
  done
  wait "$pid"
}
# dock WHAT CMD...: run a docker command; when it fails, say whether
# docker went away.
dock() {
  local what="$1"; shift
  "$@" && return 0
  if ! alive; then
    echo "release.sh: docker went away during $what: the Docker daemon did not answer within ${PING_S}s (a Docker Desktop restart?); nothing of this run is a result; run it again when docker answers" >&2
  else
    echo "release.sh: $what failed" >&2
  fi
  exit 1
}
NATIVE=""
if [[ "$DARWIN" == 0 ]]; then
alive || { echo "release.sh: docker went away: the Docker daemon did not answer within ${PING_S}s; nothing was built" >&2; exit 1; }

ENGINE="$(dock "the engine query" docker version --format '{{.Server.Arch}}')"
case "$ENGINE" in
  arm64|aarch64) NATIVE=linux/arm64 ;;
  amd64|x86_64) NATIVE=linux/amd64 ;;
  *) NATIVE="" ;;
esac
fi
if [[ -z "$PLATFORM" ]]; then
  [[ -n "$NATIVE" ]] || { echo "release.sh: unknown docker server arch; pass --platform" >&2; exit 2; }
  PLATFORM="$NATIVE"
fi
case "$PLATFORM" in
  linux/amd64) TRIPLE=x86_64-unknown-linux-gnu ;;
  linux/arm64) TRIPLE=aarch64-unknown-linux-gnu ;;
  darwin/arm64) TRIPLE=aarch64-apple-darwin ;;
esac
# The client's target: static musl on Linux (R127), native on darwin.
case "$TRIPLE" in *-linux-gnu) CTRIPLE="${TRIPLE%-gnu}-musl" ;; *) CTRIPLE="$TRIPLE" ;; esac

VERSION="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)"
[[ -n "$VERSION" ]] || { echo "release.sh: no workspace version" >&2; exit 1; }
COMMIT="$(git rev-parse HEAD)"
SOURCE_DATE_EPOCH="$(git log -1 --format=%ct)"
if [[ -n "$(git status --porcelain --untracked-files=normal)" ]]; then
  if [[ "$ALLOW_DIRTY" != 1 ]]; then
    echo "release.sh: the tree is dirty; commit, or pass --allow-dirty" >&2
    exit 1
  fi
  VERSION="${VERSION}-dirty"
fi
ARCH="${PLATFORM#linux/}"

# A foreign image never takes a name the native flow or the quick start
# uses (ops/quickstart/quickstart.sh: lanternfish/daemon:<version>, else
# <version>-dirty): its tag must end in -<arch> and be none of these.
if [[ "$IMAGE" == 1 && "$PLATFORM" != "$NATIVE" ]]; then
  [[ -n "$TAG" ]] || {
    echo "release.sh: --image for $PLATFORM on a ${NATIVE:-unknown} engine needs --tag lanternfish/daemon:${VERSION}-${ARCH}: the default tags would move lanternfish/daemon:<version> off the engine's own image" >&2
    exit 2; }
  BASE="${VERSION%-dirty}"
  for r in "$BASE" "$BASE-dirty" "$VERSION" "$VERSION-dirty" "$BASE-${COMMIT:0:12}" "$VERSION-${COMMIT:0:12}"; do
    [[ "$TAG" != "lanternfish/daemon:$r" ]] || {
      echo "release.sh: --tag $TAG is a name the native release or the quick start uses; a $PLATFORM image takes lanternfish/daemon:${VERSION}-${ARCH} (or another name ending in -${ARCH})" >&2
      exit 2; }
  done
  [[ "$TAG" == *"-$ARCH" ]] || {
    echo "release.sh: --tag for a $PLATFORM image must end in -${ARCH} (e.g. lanternfish/daemon:${VERSION}-${ARCH}), not $TAG" >&2
    exit 2; }
fi
# Nor does a native image take the other architecture's suffix.
if [[ "$IMAGE" == 1 && -n "$TAG" ]]; then
  for o in amd64 arm64; do
    [[ "$o" == "$ARCH" || "$TAG" != *"-$o" ]] || {
      echo "release.sh: --tag $TAG ends in -$o, but this is a $PLATFORM image" >&2
      exit 2; }
  done
fi

OUT="${OUT:-dist/${VERSION}/${PLATFORM//\//-}}"
SHOWN="$OUT"
refuse_out() { echo "release.sh: --out $SHOWN: $*; nothing was removed" >&2; exit 2; }
[[ "$OUT" != *$'\n'* ]] || refuse_out "the name holds a newline"
while [[ "$OUT" == */ && "$OUT" != / ]]; do OUT="${OUT%/}"; done
[[ "$OUT" != / ]] || refuse_out "it is the root"
[[ "$OUT" == /* ]] || OUT="$ROOT/$OUT"
PART="$OUT.partial"

# The only names a release output holds (and DIR.partial's marker): the
# tarball and image archive by their exact names for this version (clean
# or -dirty) and this target (L-5), never a lookalike.
release_name() {
  local v
  case "$1" in
    BUILDINFO.json|SHA256SUMS|IMAGE-SHA256SUMS|lanternfish|lanternfish-daemon|lfrg|.release-partial|.archive-daemon) return 0 ;;
    # What buildx's local exporter may add (attestations), if it does.
    provenance.json|sbom*.spdx.json) return 0 ;;
  esac
  for v in "${VERSION%-dirty}" "${VERSION%-dirty}-dirty"; do
    case "$1" in
      "lanternfish-$v-$TRIPLE.tar.gz"|"lanternfish-client-$v-$CTRIPLE.tar.gz"|"lanternfish-daemon-$v-$ARCH.tar.gz"|"lanternfish-daemon-$v-$ARCH.tar.gz.tmp") return 0 ;;
      "lanternfish-quickstart-$v.tar.gz") [[ "$DARWIN" == 0 ]] && return 0 ;;
    esac
  done
  return 1
}
# check_out DIR: refuse DIR unless it is absent or a safe previous output
# (see the header); sets G to its resolved path ("" when absent).
check_out() {
  local d="$1" f strange=""
  G=""
  [[ ! -L "$d" ]] || refuse_out "$d is a link"
  [[ -e "$d" ]] || return 0
  [[ -d "$d" ]] || refuse_out "$d is not a directory"
  G="$(cd "$d" && pwd -P)" || refuse_out "$d does not resolve"
  case "$G" in /?*) ;; *) refuse_out "$d does not resolve to an absolute path" ;; esac
  if [[ "$G" -ef / || "$G" -ef "${HOME:-/}" || "$G" -ef "$ROOT" ]]; then
    refuse_out "$G is the root, the home directory or the repository"
  fi
  case "$ROOT/" in "$G"/*) refuse_out "$G holds the repository" ;; esac
  if [[ -n "$(ls -A "$G")" && ! -f "$G/BUILDINFO.json" && ! -f "$G/.release-partial" ]]; then
    refuse_out "$G is not empty and is not a previous release output (no BUILDINFO.json)"
  fi
  for f in "$G"/* "$G"/.[!.]* "$G"/..?*; do
    [[ -e "$f" || -L "$f" ]] || continue
    if ! release_name "${f##*/}" || [[ -L "$f" || ! -f "$f" ]]; then strange+=" ${f##*/}"; fi
  done
  [[ -z "$strange" ]] || refuse_out "$G holds what a release does not make:$strange"
}
# empty_out DIR: remove a checked previous output: its release files by
# name, then the directory itself (rmdir: never anything else).
empty_out() {
  local f
  check_out "$1"
  [[ -n "$G" ]] || return 0
  for f in "$G"/* "$G"/.[!.]* "$G"/..?*; do
    [[ -e "$f" ]] || continue
    rm -f -- "$f" || refuse_out "$G could not be emptied"
  done
  rmdir "$G" || refuse_out "$G could not be emptied"
}
check_out "$OUT"      # refused now, before any build; replaced only at the end
empty_out "$PART"
mkdir -p "$PART"
: >"$PART/.release-partial"
DONE=0
NOT_A_RESULT='[[ $DONE == 1 ]] || echo "release.sh: no release: what this run made is in $PART, which is not a result (the next run removes it)" >&2'
trap "$NOT_A_RESULT" EXIT
if [[ "$DARWIN" == 1 ]]; then
  # The client alone, native (ops/release/build-darwin.sh); checked as
  # the Linux outputs are: sums, BUILDINFO's target, the binary's
  # machine (Mach-O 64-bit, arm64).
  bash "$ROOT/ops/release/build-darwin.sh" "$PART" "$VERSION" "$COMMIT" "$SOURCE_DATE_EPOCH"
  (cd "$PART" && shasum -a 256 -c SHA256SUMS >/dev/null)
  got="$(sed -n 's/^[[:space:]]*"target":[[:space:]]*"\([^"]*\)".*$/\1/p' "$PART/BUILDINFO.json" | sed -n 1p)"
  [[ "$got" == "$TRIPLE" ]] || { echo "release.sh: ARCH MISMATCH: BUILDINFO.json target is '${got}', needs $TRIPLE" >&2; exit 1; }
  [[ -f "$PART/lanternfish-client-${VERSION}-${TRIPLE}.tar.gz" ]] || { echo "release.sh: no lanternfish-client-${VERSION}-${TRIPLE}.tar.gz" >&2; exit 1; }
  # mach_header_64: magic cffaedfe, cputype 0100000c (CPU_TYPE_ARM64), LE.
  got="$(od -An -tx1 -N8 "$PART/lfrg" | tr -d ' \n')"
  [[ "$got" == cffaedfe0c000001 ]] || { echo "release.sh: ARCH MISMATCH: lfrg is not a 64-bit arm64 Mach-O (header $got)" >&2; exit 1; }
  echo "release.sh: $PLATFORM checked: $TRIPLE"
  empty_out "$OUT"
  [[ ! -e "$OUT" ]] || { echo "release.sh: $SHOWN appeared during the run (another release?); this one stays in $PART" >&2; exit 1; }
  rm -f "$PART/.release-partial"
  mkdir -p "$(dirname "$OUT")"
  mv "$PART" "$OUT"
  DONE=1
  echo "release.sh: $SHOWN"
  cat "$OUT/SHA256SUMS"
  exit 0
fi
BUILDER="$(cat ops/release/builder.digest)"
RUNTIME="$(cat ops/release/runtime.digest)"

args=(
  -f ops/release/Dockerfile
  --platform "$PLATFORM"
  --build-arg "BUILDER=$BUILDER"
  --build-arg "RUNTIME=$RUNTIME"
  --build-arg "SOURCE_DATE_EPOCH=$SOURCE_DATE_EPOCH"
  --build-arg "LANTERNFISH_GIT_COMMIT=$COMMIT"
  --build-arg "LF_VERSION=$VERSION"
)

build_dist() { # DEST [extra buildx args...]: DEST is new or empty
  local dest="$1"; shift
  mkdir -p "$dest"
  dock "the build" docker buildx build "${args[@]}" "$@" --target dist --output "type=local,dest=$dest" .
}

# check_arch DIR: what the build recorded and what it wrote name $PLATFORM.
check_arch() {
  local dir="$1" got f
  got="$(sed -n 's/^[[:space:]]*"target":[[:space:]]*"\([^"]*\)".*$/\1/p' "$dir/BUILDINFO.json" | sed -n 1p)"
  [[ "$got" == "$TRIPLE" ]] ||
    { echo "release.sh: ARCH MISMATCH: BUILDINFO.json target is '${got}', --platform $PLATFORM needs $TRIPLE" >&2; return 1; }
  [[ -f "$dir/lanternfish-${VERSION}-${TRIPLE}.tar.gz" ]] ||
    { echo "release.sh: ARCH MISMATCH: no lanternfish-${VERSION}-${TRIPLE}.tar.gz in $dir" >&2; return 1; }
  [[ -f "$dir/lanternfish-client-${VERSION}-${CTRIPLE}.tar.gz" ]] ||
    { echo "release.sh: ARCH MISMATCH: no lanternfish-client-${VERSION}-${CTRIPLE}.tar.gz in $dir" >&2; return 1; }
  # The quick-start archive: its layout, modes, mtimes and stamp.
  [[ -f "$dir/lanternfish-quickstart-${VERSION}.tar.gz" ]] ||
    { echo "release.sh: no lanternfish-quickstart-${VERSION}.tar.gz in $dir" >&2; return 1; }
  python3 -I "$ROOT/ops/release/manifest.py" check-quickstart "$dir/lanternfish-quickstart-${VERSION}.tar.gz" "$VERSION" "$SOURCE_DATE_EPOCH" ||
    { echo "release.sh: the quick-start archive in $dir was refused (above)" >&2; return 1; }
  for f in lanternfish-daemon lanternfish lfrg; do
    got="$(bash "$ROOT/ops/release/elf-arch.sh" "$dir/$f" || true)"
    [[ "$got" == "${PLATFORM#linux/}" ]] ||
      { echo "release.sh: ARCH MISMATCH: $f is ${got:-not a 64-bit little-endian amd64 or arm64 ELF}, --platform $PLATFORM" >&2; return 1; }
  done
}

build_dist "$PART"
(cd "$PART" && shasum -a 256 -c SHA256SUMS >/dev/null)
check_arch "$PART"
echo "release.sh: $PLATFORM checked: $TRIPLE"

if [[ "$REPRO" == 1 ]]; then
  SECOND="$(mktemp -d "${TMPDIR:-/tmp}/lanternfish-repro.XXXXXX")"
  trap 'rm -rf "$SECOND"; '"$NOT_A_RESULT" EXIT
  build_dist "$SECOND/out" --no-cache
  check_arch "$SECOND/out"
  if cmp -s "$PART/SHA256SUMS" "$SECOND/out/SHA256SUMS"; then
    echo "release.sh: reproducible (two builds, identical SHA256SUMS)"
  else
    echo "release.sh: NOT reproducible" >&2
    diff "$PART/SHA256SUMS" "$SECOND/out/SHA256SUMS" >&2 || true
    for f in lanternfish-daemon lanternfish; do
      cmp "$PART/$f" "$SECOND/out/$f" >&2 || true
    done
    exit 1
  fi
fi

if [[ "$IMAGE" == 1 && -n "$TAG" ]]; then
  dock "the image build" docker buildx build "${args[@]}" --provenance=false --sbom=false --load -t "$TAG" .
elif [[ "$IMAGE" == 1 ]]; then
  dock "the image build" docker buildx build "${args[@]}" --provenance=false --sbom=false --load \
    -t "lanternfish/daemon:${VERSION}" -t "lanternfish/daemon:${VERSION}-${COMMIT:0:12}" .
fi
if [[ "$IMAGE" == 1 ]]; then
  LOADED="${TAG:-lanternfish/daemon:${VERSION}}"
  GOT="$(dock "the image check" docker image inspect -f '{{.Os}}/{{.Architecture}}' "$LOADED")"
  [[ "$GOT" == "$PLATFORM" ]] ||
    { echo "release.sh: ARCH MISMATCH: $LOADED is $GOT, --platform $PLATFORM (it stays loaded under that name)" >&2; exit 1; }
fi

if [[ "$ARCHIVE" == 1 ]]; then
  # The image was loaded for one platform (--platform), and docker save
  # writes what the local store holds; the archive's name says which.
  # The local image ($LOCAL) is saved and renamed in the file to the
  # published name ($SAVED); the local store is not touched.
  NAME="lanternfish-daemon-${VERSION}-${ARCH}.tar.gz"
  LOCAL="${TAG:-lanternfish/daemon:${VERSION}}"
  SAVED="lanternfish/daemon:${VERSION}"
  { dock "the image save" docker save "$LOCAL" |
      python3 -I "$ROOT/ops/release/image-name.py" "$LOCAL" "$SAVED" |
      gzip -n -9 >"$PART/$NAME.tmp"; } ||
    { echo "release.sh: the archive $NAME was not written (above)" >&2; exit 1; }
  mv -f "$PART/$NAME.tmp" "$PART/$NAME"
  # The archive itself: exactly one image, loading as $SAVED and nothing
  # else; that image's platform, and the ELF machine of its daemon binary
  # as its layers leave it (whiteouts applied).
  FACTS="$(python3 -I "$ROOT/ops/release/archive-facts.py" "$PART/$NAME" "$SAVED" "$PART/.archive-daemon")" ||
    { echo "release.sh: the archive $NAME could not be read (above)" >&2; exit 1; }
  grep -qxF "name $SAVED" <<<"$FACTS" ||
    { echo "release.sh: ARCHIVE MISMATCH: $NAME does not load as $SAVED: $(grep '^name ' <<<"$FACTS" | tr '\n' ' ')" >&2; exit 1; }
  grep -qxF "platform $PLATFORM" <<<"$FACTS" ||
    { echo "release.sh: ARCH MISMATCH: the archive's image is $(sed -n 's/^platform //p' <<<"$FACTS"), --platform $PLATFORM" >&2; exit 1; }
  GOT="$(bash "$ROOT/ops/release/elf-arch.sh" "$PART/.archive-daemon" || true)"
  rm -f "$PART/.archive-daemon"
  [[ "$GOT" == "$ARCH" ]] ||
    { echo "release.sh: ARCH MISMATCH: the archive's lanternfish-daemon is ${GOT:-not a 64-bit amd64 or arm64 ELF}, --platform $PLATFORM" >&2; exit 1; }
  (cd "$PART" && shasum -a 256 "$NAME" >IMAGE-SHA256SUMS && shasum -a 256 -c IMAGE-SHA256SUMS >/dev/null)
fi

# Every check passed: the previous DIR (checked again) goes, and
# DIR.partial becomes DIR.
empty_out "$OUT"
[[ ! -e "$OUT" ]] || { echo "release.sh: $SHOWN appeared during the run (another release?); this one stays in $PART" >&2; exit 1; }
rm -f "$PART/.release-partial"
mkdir -p "$(dirname "$OUT")"
mv "$PART" "$OUT"
DONE=1
echo "release.sh: $SHOWN"
cat "$OUT/SHA256SUMS"
if [[ "$ARCHIVE" == 1 ]]; then
  echo "release.sh: image archive $SHOWN/$NAME (it loads as $SAVED; the local image keeps its tag $LOCAL)"
  cat "$OUT/IMAGE-SHA256SUMS"
fi
