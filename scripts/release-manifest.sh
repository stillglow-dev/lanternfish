#!/usr/bin/env bash
# The release MANIFEST (design notes, not published), R127:
#
#   scripts/release-manifest.sh assemble [--complete|--partial] --out DIR SRC...
#   scripts/release-manifest.sh verify [--complete|--partial] DIR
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
#           versions or two commits are refused. The quick-start archive
#           (lanternfish-quickstart-<version>.tar.gz) comes from every
#           Linux build and is taken once; copies that differ are refused.
# verify    checks DIR against its MANIFEST: exactly the listed files, each
#           hash, each BUILDINFO's sizes and hashes, a glibc floor for each
#           dynamic Linux binary, lfrg recorded static; each image archive
#           read (one image, named exactly lanternfish/daemon:<version>,
#           of its arch), and one for every Linux arch built when any is
#           there; the quick-start archive read (its files, modes, owners,
#           mtimes and version stamp). It does not check MANIFEST.sig (that is
#           `ssh-keygen -Y verify`, design notes, not published).
# --complete  the release as published: also requires every asset of the
#           install contract (both Linux targets' server and client
#           archives, the arm64 macOS client, the quick-start archive),
#           and refuses an image archive: a public release carries none
#           (install.sh --try builds the image from the server archive).
#           Without it a one-build fragment, or an offline hand-over
#           with its image archives, verifies.
#
# --partial  the Linux builds without the macOS client (both Linux targets'
#           server and client archives and the quick-start archive, no
#           macOS file, no image archive): for the Linux install tests when
#           the macOS build is not there. It prints `PARTIAL: no macOS
#           client, not a release`; --complete and release-finish.sh refuse
#           it, and it is kept in a directory named release-partial, never
#           release/. Its MANIFEST lists PARTIAL-NOT-A-RELEASE.txt, so the
#           signed bytes themselves say so: plain verify, verify
#           --complete, release-sign.sh, release-finish.sh and another
#           assemble refuse a directory that lists it, whatever it is
#           called. Exclusive with --complete.
#
# Signing is scripts/release-sign.sh, with the release maintainer's key. Logic:
# ops/release/manifest.py.
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
M="$ROOT/ops/release/manifest.py"
usage() { sed -n '2,48p' "$0" >&2; exit 2; }
[[ $# -ge 1 ]] || usage
case "$1" in
  verify)
    shift
    c=(); while [[ "${1:-}" == --complete || "${1:-}" == --partial ]]; do c+=("$1"); shift; done
    [[ $# -eq 1 ]] || usage
    exec python3 -I "$M" verify ${c[@]+"${c[@]}"} "$1" ;;
  assemble)
    shift
    c=(); while [[ "${1:-}" == --complete || "${1:-}" == --partial ]]; do c+=("$1"); shift; done
    [[ "${1:-}" == --out && $# -ge 3 ]] || { echo "release-manifest.sh: assemble needs --out DIR and at least one SRC" >&2; exit 2; }
    out="$2"; shift 2
    exec python3 -I "$M" assemble ${c[@]+"${c[@]}"} "$out" "$@" ;;
  -h|--help) sed -n '2,48p' "$0"; exit 0 ;;
  *) usage ;;
esac
