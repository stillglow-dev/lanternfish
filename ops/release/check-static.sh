#!/usr/bin/env bash
# Check that an ELF binary is statically linked (R127: lfrg):
#
#   ops/release/check-static.sh OBJDUMP FILE
#
# OBJDUMP is binutils' objdump for FILE's machine (build-inner.sh passes
# the cross one when cross-compiling). Static means objdump read FILE as
# an ELF file and found no NEEDED library and no program interpreter
# (INTERP header or .interp section). Fail closed: objdump failing, or
# not reading an ELF file, is a refusal, never a pass.
set -euo pipefail
[[ $# -eq 2 ]] || { echo "check-static.sh: usage: check-static.sh OBJDUMP FILE" >&2; exit 2; }
OBJDUMP="$1" F="$2"
[[ -f "$F" ]] || { echo "check-static.sh: $F is not a file" >&2; exit 1; }
p="$("$OBJDUMP" -p "$F" 2>&1)" || { echo "check-static.sh: $OBJDUMP -p failed on $F: $p" >&2; exit 1; }
h="$("$OBJDUMP" -h "$F" 2>&1)" || { echo "check-static.sh: $OBJDUMP -h failed on $F: $h" >&2; exit 1; }
for t in "$p" "$h"; do
  grep -qE 'file format elf(32|64)-' <<<"$t" ||
    { echo "check-static.sh: $OBJDUMP did not read $F as an ELF file" >&2; exit 1; }
done
if grep -qE '^[[:space:]]*NEEDED[[:space:]]' <<<"$p" || grep -qE '^[[:space:]]*INTERP[[:space:]]' <<<"$p" ||
  grep -qE '[[:space:]]\.interp([[:space:]]|$)' <<<"$h"; then
  echo "check-static.sh: $F is not static" >&2
  grep -E '^[[:space:]]*(NEEDED|INTERP)[[:space:]]' <<<"$p" >&2 || true
  exit 1
fi
echo "check-static.sh: $F is static"
