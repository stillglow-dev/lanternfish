#!/usr/bin/env bash
# The release MANIFEST (design notes, not published), R127:
#
#   scripts/release-manifest.sh assemble --out DIR SRC...
#   scripts/release-manifest.sh verify DIR
#
# assemble  copies the archives of each SRC (a scripts/release.sh output,
#           or an assembled directory such as the amd64 workflow's
#           fragment) and its BUILDINFO, as BUILDINFO-<target>.json, into
#           DIR (absent or empty), and writes DIR/MANIFEST, unsigned:
#             lanternfish-release <version>
#             <sha256>  <name>          (one per file, sorted)
#           Sizes, targets, glibc floors (lfrg: static musl, none) and
#           the commit are in the
#           BUILDINFO files the MANIFEST lists. A -dirty build, two
#           versions or two commits are refused.
# verify    checks DIR against its MANIFEST: exactly the listed files, each
#           hash, each BUILDINFO's sizes and hashes, a glibc floor for each
#           dynamic Linux binary, lfrg recorded static. It does not check MANIFEST.sig (that is
#           `ssh-keygen -Y verify`, design notes, not published).
#
# Signing is scripts/release-sign.sh, with the release maintainer's key. Logic:
# ops/release/manifest.py.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
M="$ROOT/ops/release/manifest.py"
usage() { sed -n '2,21p' "$0" >&2; exit 2; }
[[ $# -ge 1 ]] || usage
case "$1" in
  verify)
    [[ $# -eq 2 ]] || usage
    exec python3 -I "$M" verify "$2" ;;
  assemble)
    shift
    [[ "${1:-}" == --out && $# -ge 3 ]] || { echo "release-manifest.sh: assemble needs --out DIR and at least one SRC" >&2; exit 2; }
    out="$2"; shift 2
    exec python3 -I "$M" assemble "$out" "$@" ;;
  -h|--help) sed -n '2,21p' "$0"; exit 0 ;;
  *) usage ;;
esac
