#!/usr/bin/env bash
# The Debian packages in the lanternfish image and their sources (design
# notes, not published):
#
#   scripts/release-image-sources.sh list ARCHIVE...
#   scripts/release-image-sources.sh collect --version V --out DIR
#       [--cache DIR] [--offline] [--epoch N] ARCHIVE...
#
# ARCHIVE is an image archive (lanternfish-daemon-<v>-<arch>.tar.gz, as
# scripts/release.sh --image-archive writes it), read without loading it.
# list      every Debian package in the image: arch, package, version,
#           source package, source version, licence source (its copyright
#           file in the image); Built-Using sources too.
# collect   the same over every ARCHIVE, then the exact source package of
#           each (source, version) from snapshot.debian.org, each file
#           checked against its sha1 there and the sha256 in its .dsc,
#           into DIR/lanternfish-image-sources-<V>.tar (deterministic).
#           Any source that cannot be found or checked stops it, and no
#           file is written. Network: snapshot.debian.org only.
#
# For an offline hand-over only (an image archive given to a site
# directly, with the sources of its packages). A public release carries no
# image archive and no image sources: install.sh --try builds the image on
# the user's engine from the server archive (docs/releasing.md).
#
# Logic and details: ops/release/image-sources.py.
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
case "${1:-}" in
  list|collect) exec python3 -I "$ROOT/ops/release/image-sources.py" "$@" ;;
  -h|--help) sed -n '2,/^[^#]/{/^#/p;}' "$0"; exit 0 ;;
  *) sed -n '2,/^[^#]/{/^#/p;}' "$0" >&2; exit 2 ;;
esac
