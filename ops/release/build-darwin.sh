#!/usr/bin/env bash
# The darwin-arm64 client build (R127), native on an Apple silicon Mac:
# lfrg with the dist profile, its archive, SHA256SUMS and BUILDINFO.json.
# Called by scripts/release.sh --platform darwin/arm64, which owns the
# output directory and its checks:
#
#   ops/release/build-darwin.sh OUT VERSION COMMIT SOURCE_DATE_EPOCH
#
# Not the pinned builder: the toolchain is rust-toolchain.toml's, through
# rustup, and the result is not claimed reproducible (design notes, not published). Paths are remapped (the checkout to /src, CARGO_HOME to /cargo,
# the target dir to /target) and the binary is refused if it still holds
# the home directory. The linker's ad-hoc signature is the only one
# (D93); the binary is refused if `codesign -v` fails. No glibc floor (no
# glibc); BUILDINFO.json records the Mach-O minimum macOS (minos).
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
[[ $# -eq 4 ]] || { echo "build-darwin.sh: usage: build-darwin.sh OUT VERSION COMMIT SOURCE_DATE_EPOCH" >&2; exit 2; }
OUT="$1" LF_VERSION="$2" COMMIT="$3" SOURCE_DATE_EPOCH="$4"
[[ "$(uname -s)/$(uname -m)" == Darwin/arm64 ]] || { echo "build-darwin.sh: needs an arm64 Mac (this is $(uname -s)/$(uname -m))" >&2; exit 2; }
[[ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" == 0 ]] || { echo "build-darwin.sh: running under Rosetta; run from a native arm64 shell" >&2; exit 2; }
ROOT="$(cd "$(dirname "$0")/../.." && pwd -P)"
cd "$ROOT"
TARGET=aarch64-apple-darwin
export LC_ALL=C TZ=UTC CARGO_INCREMENTAL=0 SOURCE_DATE_EPOCH LANTERNFISH_GIT_COMMIT="$COMMIT"
umask 022

TDIR="$(cargo metadata --locked --format-version 1 --no-deps | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
CHOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTFLAGS="--remap-path-prefix=$ROOT=/src --remap-path-prefix=$CHOME=/cargo --remap-path-prefix=$TDIR=/target"
cargo build --locked --profile dist --target "$TARGET" -p lanternfish-client --bin lfrg
BIN="$TDIR/$TARGET/dist/lfrg"
ops/release/check-no-seams.sh "$BIN"
if LC_ALL=C grep -aqF "$HOME" "$BIN"; then
  echo "build-darwin.sh: lfrg holds the home directory's path; refusing to ship it" >&2
  exit 1
fi
codesign -v "$BIN" || { echo "build-darwin.sh: codesign -v fails on lfrg" >&2; exit 1; }
MINOS="$(otool -l "$BIN" | awk '/LC_BUILD_VERSION/ { b = 1 } b && !n && $1 == "minos" { print $2; n = 1 }')"
[[ "$MINOS" =~ ^[0-9]+\.[0-9]+ ]] || { echo "build-darwin.sh: no LC_BUILD_VERSION minos in lfrg" >&2; exit 1; }

# Licences: every crate lfrg links must be in THIRD-PARTY-LICENSES.md.
cargo tree --locked --target "$TARGET" --edges normal,build --prefix none --format '{p}' -p lanternfish-client \
  | sed 's/ (\*)$//; s/ (proc-macro)//; s| (/[^)]*)||' | grep -v -e '^lanternfish' -e '^$' | sort -u >"$OUT/.crates-used"
awk -F' [|] ' '/^[|] [A-Za-z0-9_-]+ [|] [0-9]/ { print substr($1, 3) " v" $2 }' THIRD-PARTY-LICENSES.md | sort -u >"$OUT/.crates-listed"
missing="$(comm -23 "$OUT/.crates-used" "$OUT/.crates-listed")"
rm -f "$OUT/.crates-used" "$OUT/.crates-listed"
[[ -z "$missing" ]] || { echo "build-darwin.sh: crates missing from THIRD-PARTY-LICENSES.md:" >&2; echo "$missing" >&2; exit 1; }

CNAME="lanternfish-client-${LF_VERSION}-${TARGET}"
STAGE="$(mktemp -d "${TMPDIR:-/tmp}/lanternfish-darwin.XXXXXX")"
# bash 3.2 (macOS /bin/bash) enters an EXIT trap with $?=0 after a set -u abort and exits 0;
# `finished` is set as the last line of the normal path so the trap can tell.
finished=0
cleanup() { local rc=$?; rm -rf "$STAGE"; [ "$finished" = 1 ] || exit $(( rc ? rc : 2 )); }
trap cleanup EXIT
mkdir -p "$STAGE/$CNAME/bin"
install -m 0755 "$BIN" "$STAGE/$CNAME/bin/lfrg"
install -m 0644 LICENSE NOTICE THIRD-PARTY-LICENSES.md THIRD-PARTY-LICENSE-TEXTS.txt "$STAGE/$CNAME/"
chmod 0755 "$STAGE/$CNAME" "$STAGE/$CNAME/bin"
python3 -I ops/release/det-tar.py "$OUT/$CNAME.tar.gz" "$STAGE" "$CNAME" "$SOURCE_DATE_EPOCH"
install -m 0755 "$BIN" "$OUT/lfrg"
(cd "$OUT" && shasum -a 256 "$CNAME.tar.gz" lfrg >SHA256SUMS)
SIZE="$(wc -c <"$OUT/$CNAME.tar.gz" | tr -d ' ')"
SHA="$(shasum -a 256 "$OUT/$CNAME.tar.gz" | cut -d' ' -f1)"
# built_by: begin
# Who built it: a GitHub-hosted runner, or some other machine. Informational
# (the environment is the builder's word); the values are cut to a safe set
# of characters because they go into JSON.
if [[ "${GITHUB_ACTIONS:-}" == true && "${RUNNER_ENVIRONMENT:-}" == github-hosted ]]; then
  BUILT_BY="GitHub-hosted runner ($(printf %s "${ImageOS:-unknown}" | tr -cd 'A-Za-z0-9._-'), image $(printf %s "${ImageVersion:-unknown}" | tr -cd 'A-Za-z0-9._-'))"
elif [[ "${GITHUB_ACTIONS:-}" == true ]]; then
  BUILT_BY="GitHub Actions on a self-hosted runner, not a hosted one"
else
  BUILT_BY="a local machine, not a hosted runner"
fi
# built_by: end
cat >"$OUT/BUILDINFO.json" <<JSON
{
  "version": "${LF_VERSION}",
  "commit": "${COMMIT}",
  "source_date_epoch": ${SOURCE_DATE_EPOCH},
  "target": "${TARGET}",
  "toolchain": "$(rustc -V)",
  "built_by": "${BUILT_BY}",
  "builder": "native macOS $(sw_vers -productVersion) $(uname -m), not a pinned builder; not claimed reproducible",
  "cargo_lock_sha256": "$(shasum -a 256 Cargo.lock | cut -d' ' -f1)",
  "profile": "dist",
  "macos_min": "${MINOS}",
  "signature": "ad-hoc (linker); no Developer ID",
  "files": [
    {"name": "${CNAME}.tar.gz", "size": ${SIZE}, "sha256": "${SHA}"}
  ]
}
JSON
cat "$OUT/SHA256SUMS"
finished=1
