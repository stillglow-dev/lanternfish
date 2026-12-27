#!/usr/bin/env bash
# Build Zoekt from source at the commit pinned in ../ZOEKT_PIN and install
# zoekt-git-index, zoekt-index, zoekt-webserver and zoekt into $GOBIN
# (default ~/go/bin). The source checkout lives in the data directory, never
# in the repo: ${LANTERNFISH_DATA:-$HOME/lanternfish-data}/tmp/zoekt-src.
#
# Fetching uses hardened git: no hooks, no global/system config, and only the
# https protocol allowed.
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
export LC_ALL=C
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
pin="$(tr -d '[:space:]' < "$here/../ZOEKT_PIN")"
data="${LANTERNFISH_DATA:-$HOME/lanternfish-data}"
src="$data/tmp/zoekt-src"
gobin="${GOBIN:-$HOME/go/bin}"
git="${LANTERNFISH_GIT:-/opt/homebrew/bin/git}"
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0
hg=("$git" -c core.hooksPath=/dev/null -c protocol.allow=never -c protocol.https.allow=always)

if [ ! -d "$src/.git" ]; then
  "${hg[@]}" init -q "$src"
fi
if [ "$("${hg[@]}" -C "$src" rev-parse -q --verify HEAD 2>/dev/null || true)" != "$pin" ]; then
  "${hg[@]}" -C "$src" fetch -q --depth 1 https://github.com/sourcegraph/zoekt "$pin"
  "${hg[@]}" -C "$src" checkout -q --detach "$pin"
fi
test "$("${hg[@]}" -C "$src" rev-parse HEAD)" = "$pin"

mkdir -p "$gobin"
cd "$src"
GOBIN="$gobin" go install ./cmd/zoekt-git-index ./cmd/zoekt-index ./cmd/zoekt-webserver ./cmd/zoekt
echo "zoekt $pin installed into $gobin"
