#!/usr/bin/env bash
# The release build, run inside the builder stage of ops/release/Dockerfile
# (design notes, not published). Everything happens at fixed paths (/src,
# /build, /usr/local/cargo), so the host's checkout path never reaches the
# binaries. Inputs: SOURCE_DATE_EPOCH, LANTERNFISH_GIT_COMMIT, LF_VERSION
# (e.g. 0.1.0 or 0.1.0-dirty). Output: /out/ (binaries, the server
# tarball, the client tarball (R127: lfrg), the quick-start archive
# (platform-neutral; BUILDINFO.json's "quickstart"), SHA256SUMS, BUILDINFO.json with
# each file's size and sha256 and each binary's glibc floor). No network: cargo runs --offline after the
# Dockerfile's separate fetch step.
set -euo pipefail

: "${SOURCE_DATE_EPOCH:?}" "${LANTERNFISH_GIT_COMMIT:?}" "${LF_VERSION:?}" "${LF_BUILDER:?}"
export LC_ALL=C TZ=UTC CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/build/target
export SOURCE_DATE_EPOCH LANTERNFISH_GIT_COMMIT
umask 022
cd /src

# The toolchain file names components the slim image lacks (rustfmt,
# clippy); pin the image's toolchain explicitly so rustup never downloads.
export RUSTUP_TOOLCHAIN=1.100.1
HOST="$(rustc -vV | sed -n 's/^host: //p')"
case "${LF_TARGETARCH:-}" in
  amd64) TARGET=x86_64-unknown-linux-gnu ;;
  arm64) TARGET=aarch64-unknown-linux-gnu ;;
  "") TARGET="$HOST" ;;
  *) echo "build-inner.sh: unsupported LF_TARGETARCH $LF_TARGETARCH" >&2; exit 1 ;;
esac
CTARGET="${TARGET%-gnu}-musl"
TUP() { local t="${1//-/_}"; echo "${t^^}"; }
if [[ "$TARGET" == "$HOST" ]]; then
  # Native: the daemon as before (no --target); cc-rs looks for
  # <arch>-linux-musl-gcc, and Debian's musl-tools ships musl-gcc.
  TARGS=() DIST="$CARGO_TARGET_DIR/dist" OBJDUMP=objdump
  export "CC_${CTARGET//-/_}=musl-gcc"
else
  # Cross (a foreign --platform, built on the engine's own): Debian's
  # gcc-<arch>-linux-gnu links both targets and compiles lfrg's C; rustc
  # links musl self-contained (its own crt and libc.a).
  X="${TARGET%%-*}-linux-gnu"
  TARGS=(--target "$TARGET") DIST="$CARGO_TARGET_DIR/$TARGET/dist" OBJDUMP="$X-objdump"
  for t in "$TARGET" "$CTARGET"; do
    export "CARGO_TARGET_$(TUP "$t")_LINKER=$X-gcc" "CC_${t//-/_}=$X-gcc" "AR_${t//-/_}=$X-ar"
  done
fi
export RUSTFLAGS="--remap-path-prefix=/src=/src --remap-path-prefix=${CARGO_HOME:-/usr/local/cargo}=/cargo -C link-arg=-Wl,--build-id=none"

cargo build --locked --offline --profile dist "${TARGS[@]}" \
  -p lanternfish-daemon -p lanternfish-index \
  --bin lanternfish-daemon --bin lanternfish
# The rg-compatible client (R127), in its own cargo invocation (built
# with the daemon, feature unification could change the daemon's bits),
# for <arch>-unknown-linux-musl: static, so no glibc floor (the gnu build
# needs GLIBC_2.39 through std's pidfd_spawnp, which Ubuntu 22.04, Debian
# 12 and RHEL 9 lack). The daemon stays gnu, in the image.
cargo build --locked --offline --profile dist --target "$CTARGET" -p lanternfish-client --bin lfrg
LFRG="$CARGO_TARGET_DIR/$CTARGET/dist/lfrg"
# No test seams in a shipped binary (fails the build).
ops/release/check-no-seams.sh "$DIST/lanternfish-daemon" "$DIST/lanternfish" \
  "$LFRG"

NAME="lanternfish-${LF_VERSION}-${TARGET}"
STAGE="/build/stage/${NAME}"
rm -rf /build/stage /out
mkdir -p "$STAGE" /out
install -m 0755 "$DIST/lanternfish-daemon" "$DIST/lanternfish" "$STAGE/"
install -m 0644 LICENSE "$STAGE/LICENSE"
install -m 0644 NOTICE "$STAGE/NOTICE"
install -m 0644 THIRD-PARTY-LICENSES.md "$STAGE/THIRD-PARTY-LICENSES.md"
install -m 0644 THIRD-PARTY-LICENSE-TEXTS.txt "$STAGE/THIRD-PARTY-LICENSE-TEXTS.txt"
install -m 0644 docs/reference-config.md "$STAGE/reference-config.md"
install -m 0644 docs/operator-guide.md "$STAGE/operator-guide.md"
install -m 0644 ops/release/lanternfish.service "$STAGE/lanternfish.service"
install -m 0644 ops/release/gitconfig "$STAGE/gitconfig"
# The Dockerfile install.sh --try builds the image with, on the user's
# engine, from this archive's files: the release image's runtime stage
# (ops/release/runtime.Dockerfile), stamped with this build's version,
# commit and source date, so it needs no --build-arg.
sed -e "s/^ARG LF_VERSION=@LF_VERSION@$/ARG LF_VERSION=${LF_VERSION}/" \
  -e "s/^ARG LANTERNFISH_GIT_COMMIT=@LANTERNFISH_GIT_COMMIT@$/ARG LANTERNFISH_GIT_COMMIT=${LANTERNFISH_GIT_COMMIT}/" \
  -e "s/^ARG SOURCE_DATE_EPOCH=@SOURCE_DATE_EPOCH@$/ARG SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH}/" \
  ops/release/runtime.Dockerfile >"$STAGE/Dockerfile"
for a in "LF_VERSION=${LF_VERSION}" "LANTERNFISH_GIT_COMMIT=${LANTERNFISH_GIT_COMMIT}" "SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH}"; do
  [[ "$(grep -cx "ARG $a" "$STAGE/Dockerfile")" == 1 ]] || { echo "build-inner.sh: the Dockerfile is not stamped with $a" >&2; exit 1; }
done
! grep -q '@[A-Z_]*@' "$STAGE/Dockerfile" || { echo "build-inner.sh: a placeholder is left in the Dockerfile" >&2; exit 1; }
chmod 0644 "$STAGE/Dockerfile"
# The quick start (design notes, not published): the script, with the
# image tag it defaults to stamped in, and its compose files. The smoke
# (ops/quickstart/smoke.sh) needs a checkout and is not shipped.
install -d -m 0755 "$STAGE/ops" "$STAGE/ops/quickstart"
sed 's/^LF_VERSION_DEFAULT="@LF_VERSION@"$/LF_VERSION_DEFAULT="'"${LF_VERSION}"'"/' \
  ops/quickstart/quickstart.sh >"$STAGE/ops/quickstart/quickstart.sh"
grep -qx "LF_VERSION_DEFAULT=\"${LF_VERSION}\"" "$STAGE/ops/quickstart/quickstart.sh"
chmod 0755 "$STAGE/ops/quickstart/quickstart.sh"
install -m 0644 ops/quickstart/compose.yaml ops/quickstart/compose.repos.yaml \
  ops/quickstart/compose.team.yaml ops/quickstart/compose.deploy.yaml \
  ops/quickstart/compose.v6.yaml "$STAGE/ops/quickstart/"

# Third-party licences: the committed THIRD-PARTY-LICENSES.md (generated by
# scripts/third-party-licenses.py, with the texts beside it) must list every
# crate this build uses. Fail closed: a crate the build links that the
# listing lacks stops the release, so no binary ships without its notices.
{ cargo tree --locked --offline --edges normal,build --prefix none \
    --format '{p}' -p lanternfish-daemon -p lanternfish-index --target "$TARGET"
  cargo tree --locked --offline --edges normal,build --prefix none \
    --format '{p}' -p lanternfish-client --target "$CTARGET"; } \
  | sed 's/ (\*)$//; s/ (proc-macro)//; s| (/src/[^)]*)||' \
  | grep -v -e '^lanternfish' -e '^$' | sort -u >/build/crates-used.txt
awk -F' [|] ' '/^[|] [A-Za-z0-9_-]+ [|] [0-9]/ { print substr($1, 3) " v" $2 }' \
  THIRD-PARTY-LICENSES.md | sort -u >/build/crates-listed.txt
if [[ -n "$(comm -23 /build/crates-used.txt /build/crates-listed.txt)" ]]; then
  echo "build-inner.sh: crates missing from THIRD-PARTY-LICENSES.md; run scripts/third-party-licenses.py:" >&2
  comm -23 /build/crates-used.txt /build/crates-listed.txt >&2
  exit 1
fi

# Deterministic tarball: sorted names, fixed mtime and owner, no gzip
# timestamp.
find "$STAGE" -exec touch -h -d "@${SOURCE_DATE_EPOCH}" {} +
tar --sort=name --mtime="@${SOURCE_DATE_EPOCH}" --owner=0 --group=0 --numeric-owner \
  --format=gnu -C /build/stage -cf - "$NAME" | gzip -n -9 >"/out/${NAME}.tar.gz"
cp "$STAGE/lanternfish-daemon" "$STAGE/lanternfish" /out/

# The client archive (design notes, not published): one top
# directory, bin/lfrg and the licences; the same deterministic flags.
CNAME="lanternfish-client-${LF_VERSION}-${CTARGET}"
CSTAGE="/build/stage-client/${CNAME}"
rm -rf /build/stage-client
mkdir -p "$CSTAGE/bin"
install -m 0755 "$LFRG" "$CSTAGE/bin/lfrg"
install -m 0644 LICENSE NOTICE THIRD-PARTY-LICENSES.md THIRD-PARTY-LICENSE-TEXTS.txt "$CSTAGE/"
find "$CSTAGE" -exec touch -h -d "@${SOURCE_DATE_EPOCH}" {} +
tar --sort=name --mtime="@${SOURCE_DATE_EPOCH}" --owner=0 --group=0 --numeric-owner \
  --format=gnu -C /build/stage-client -cf - "$CNAME" | gzip -n -9 >"/out/${CNAME}.tar.gz"
cp "$CSTAGE/bin/lfrg" /out/

# The quick-start archive (design notes, not published): quickstart.sh
# stamped with the version, its compose files, the operator guide, LICENSE
# and NOTICE. Platform-neutral: this builder's GNU tar and gzip are the
# same on both architectures, so either Linux build writes the same bytes.
bash ops/release/quickstart-archive.sh /src /out "$LF_VERSION" "$SOURCE_DATE_EPOCH"
QNAME="lanternfish-quickstart-${LF_VERSION}.tar.gz"
(cd /out && sha256sum "${NAME}.tar.gz" "${CNAME}.tar.gz" "${QNAME}" lanternfish-daemon lanternfish lfrg >SHA256SUMS)

# glibc floor: the highest GLIBC_ symbol version a binary needs (objdump
# -T, binutils, in the builder with gcc). Fail closed: no objdump, or no
# GLIBC_ version found, stops the build.
glibc_floor() {
  local v
  v="$("$OBJDUMP" -T "$1" | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/^GLIBC_//' |
    awk -F. '{ n = $1 * 1000000 + $2 * 1000 + $3; if (n > m) { m = n; v = $0 } } END { print v }')"
  [[ "$v" =~ ^2\.[0-9]+(\.[0-9]+)?$ ]] || { echo "build-inner.sh: no glibc floor read from $1" >&2; return 1; }
  echo "$v"
}
G_DAEMON="$(glibc_floor /out/lanternfish-daemon)"
G_CLI="$(glibc_floor /out/lanternfish)"
# lfrg must be static: no NEEDED library and no program interpreter (fails
# closed if objdump cannot read it).
ops/release/check-static.sh "$OBJDUMP" /out/lfrg ||
  { echo "build-inner.sh: lfrg ($CTARGET) is not static" >&2; exit 1; }
# The apt packages the build stage added (Dockerfile: pinned by version,
# from snapshot.debian.org at one timestamp): their exact versions go into
# BUILDINFO.json, so every artifact records what built it. Fail closed: a
# package not installed stops the build.
if [[ "$TARGET" == "$HOST" ]]; then
  PKGS=(musl-tools musl musl-dev)
else
  PKGS=("gcc-${X//_/-}" "binutils-${X//_/-}" "libc6-dev-${LF_TARGETARCH}-cross")
fi
BUILD_PKGS=""
for p in "${PKGS[@]}"; do
  v="$(dpkg-query -W -f='${db:Status-Abbrev}${Version}' "$p")" ||
    { echo "build-inner.sh: build package $p is not installed" >&2; exit 1; }
  [[ "$v" =~ ^ii\ ([0-9A-Za-z.+~:-]+)$ ]] ||
    { echo "build-inner.sh: build package $p is not installed ($v)" >&2; exit 1; }
  BUILD_PKGS+="${BUILD_PKGS:+, }\"$p\": \"${BASH_REMATCH[1]}\""
done
filejson() { echo "{\"name\": \"$1\", \"size\": $(stat -c %s "/out/$1"), \"sha256\": \"$(sha256sum "/out/$1" | cut -d' ' -f1)\"}"; }

LOCK_SHA="$(sha256sum Cargo.lock | cut -d' ' -f1)"
cat >/out/BUILDINFO.json <<JSON
{
  "version": "${LF_VERSION}",
  "commit": "${LANTERNFISH_GIT_COMMIT}",
  "source_date_epoch": ${SOURCE_DATE_EPOCH},
  "target": "${TARGET}",
  "toolchain": "$(rustc -V)",
  "builder": "${LF_BUILDER}",
  "cargo_lock_sha256": "${LOCK_SHA}",
  "profile": "dist",
  "glibc_floor": {"lanternfish-daemon": "${G_DAEMON}", "lanternfish": "${G_CLI}"},
  "static": {"lfrg": "${CTARGET}"},
  "build_packages": {${BUILD_PKGS}},
  "files": [
    $(filejson "${NAME}.tar.gz"),
    $(filejson "${CNAME}.tar.gz")
  ],
  "quickstart": $(filejson "${QNAME}")
}
JSON
cat /out/SHA256SUMS
