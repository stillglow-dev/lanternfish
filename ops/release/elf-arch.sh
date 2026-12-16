#!/usr/bin/env bash
# Print the Docker architecture name of a 64-bit little-endian ELF file,
# read from its header (no `file` binary needed):
#
#   ops/release/elf-arch.sh FILE    -> amd64 | arm64
#
# Exit 1, printing nothing, for anything else (not ELF, 32-bit, big-endian,
# another machine, a short or missing file). Used by scripts/release.sh and
# ops/release/smoke.sh to check that a build made what --platform asked for.
set -euo pipefail
[[ $# -eq 1 ]] || { echo "elf-arch.sh: usage: elf-arch.sh FILE" >&2; exit 2; }
[[ -f "$1" ]] || exit 1
hdr="$(od -An -tx1 -N20 "$1" | tr -d ' \n')"
# Bytes 0-3 the magic, 4 the class (02: 64-bit), 5 the data (01: little-
# endian); bytes 18-19 e_machine, little-endian (0x3e x86-64, 0xb7 AArch64).
[[ ${#hdr} -eq 40 && "${hdr:0:12}" == 7f454c460201 ]] || exit 1
case "${hdr:36:4}" in
  3e00) echo amd64 ;;
  b700) echo arm64 ;;
  *) exit 1 ;;
esac
