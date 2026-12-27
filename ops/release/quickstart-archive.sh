#!/usr/bin/env bash
# The quick-start archive (design notes, not published):
#
#   ops/release/quickstart-archive.sh ROOT OUTDIR VERSION SOURCE_DATE_EPOCH
#   ops/release/quickstart-archive.sh --stage ROOT DIR VERSION
#
# Writes OUTDIR/lanternfish-quickstart-<VERSION>.tar.gz, one top directory
# lanternfish-quickstart-<VERSION>/ holding:
#   quickstart.sh        0755, LF_VERSION_DEFAULT stamped with VERSION
#   compose.yaml, compose.repos.yaml, compose.team.yaml,
#   compose.deploy.yaml, compose.v6.yaml  0644, the files quickstart.sh
#   runs beside it
#   operator-guide.md, LICENSE, NOTICE   0644
# from the checkout at ROOT. Nothing else: no binary, no image.
#
# Deterministic: names sorted, every mtime SOURCE_DATE_EPOCH, owner and
# group 0 by number, GNU format, gzip with no name or time (the flags of
# the release tarballs, build-inner.sh). It runs in the pinned builder
# (build-inner.sh), whose GNU tar and GNU gzip are the same programs on
# both architectures, so either Linux build writes the same bytes; a tar
# that is not GNU tar is refused rather than writing other bytes.
#
# --stage writes only the directory (DIR/lanternfish-quickstart-<VERSION>/,
# DIR absent or empty), with portable tools, for tests on any machine.
set -euo pipefail

die() { echo "quickstart-archive.sh: $*" >&2; exit 1; }

STAGE_ONLY=0
if [[ "${1:-}" == --stage ]]; then
  STAGE_ONLY=1; shift
  [[ $# -eq 3 ]] || die "usage: --stage ROOT DIR VERSION"
  ROOT="$1" OUT="$2" V="$3" EPOCH=0
else
  [[ $# -eq 4 ]] || die "usage: ROOT OUTDIR VERSION SOURCE_DATE_EPOCH"
  ROOT="$1" OUT="$2" V="$3" EPOCH="$4"
fi
[[ "$V" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-dirty)?$ ]] || die "VERSION must be <x>.<y>.<z> or <x>.<y>.<z>-dirty, not $V"
[[ "$EPOCH" =~ ^[0-9]{1,12}$ ]] || die "SOURCE_DATE_EPOCH must be a number of seconds"
[[ -d "$OUT" ]] || die "$OUT is not a directory"

Q="lanternfish-quickstart-$V"
FILES=(compose.yaml compose.repos.yaml compose.team.yaml compose.deploy.yaml compose.v6.yaml)

stage() { # DIR: write DIR/$Q
  local d="$1/$Q" f
  [[ ! -e "$d" ]] || die "$d exists"
  install -d -m 0755 "$d"
  sed 's/^LF_VERSION_DEFAULT="@LF_VERSION@"$/LF_VERSION_DEFAULT="'"$V"'"/' \
    "$ROOT/ops/quickstart/quickstart.sh" >"$d/quickstart.sh"
  # Stamped exactly once, and no placeholder left.
  [[ "$(grep -c "^LF_VERSION_DEFAULT=\"$V\"\$" "$d/quickstart.sh")" == 1 ]] ||
    die "quickstart.sh was not stamped with $V"
  ! grep -q '@LF_VERSION@' "$d/quickstart.sh" || die "quickstart.sh still holds @LF_VERSION@"
  chmod 0755 "$d/quickstart.sh"
  for f in "${FILES[@]}"; do install -m 0644 "$ROOT/ops/quickstart/$f" "$d/$f"; done
  install -m 0644 "$ROOT/docs/operator-guide.md" "$d/operator-guide.md"
  install -m 0644 "$ROOT/LICENSE" "$d/LICENSE"
  install -m 0644 "$ROOT/NOTICE" "$d/NOTICE"
}

if [[ "$STAGE_ONLY" == 1 ]]; then
  stage "$OUT"
  exit 0
fi

tar --version 2>/dev/null | sed -n 1p | grep '^tar (GNU tar) ' >/dev/null ||
  die "needs GNU tar (it runs in the pinned builder, build-inner.sh): other tars write other bytes"
S="$(mktemp -d)"
trap 'rm -rf "$S"' EXIT
stage "$S"
umask 022
tar --sort=name --mtime="@$EPOCH" --owner=0 --group=0 --numeric-owner \
  --format=gnu -C "$S" -cf - "$Q" | gzip -n -9 >"$OUT/$Q.tar.gz.tmp"
mv -f "$OUT/$Q.tar.gz.tmp" "$OUT/$Q.tar.gz"
