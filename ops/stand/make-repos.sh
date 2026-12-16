#!/usr/bin/env bash
# Builds the small synthetic source repos under work/repos/<name> (deterministic:
# fixed dates and identity). Every file carries a token `lft_<repo>_<ref>` so a
# later search-leak test can grep for a ref it must not see.
set -euo pipefail
. "$(dirname "$0")/lib.sh"
OUT="$WORK/repos"; rm -rf "$OUT"; mkdir -p "$OUT"
export GIT_AUTHOR_NAME="Stand Seed" GIT_AUTHOR_EMAIL=seed@example.test
export GIT_COMMITTER_NAME="Stand Seed" GIT_COMMITTER_EMAIL=seed@example.test
n=0
commit() { # dir msg
  n=$((n + 1))
  export GIT_AUTHOR_DATE="2026-01-01T00:00:00Z +$n" GIT_COMMITTER_DATE="@$((1767225600 + n * 60)) +0000"
  git -C "$1" add -A && git -C "$1" commit -q -m "$2"
}
tok() { echo "lft_${1//-/_}_${2//[\/.-]/_}"; }
mkrepo() { # name branches...
  local r="$1" d="$OUT/$1"; shift
  git init -q -b main "$d"
  printf '# %s\nsynthetic repo for the lanternfish P7 stand\n%s\n' "$r" "$(tok "$r" main)" > "$d/README.md"
  mkdir -p "$d/src"; printf 'fn main() { println!("%s"); }\n' "$(tok "$r" main)" > "$d/src/main.rs"
  commit "$d" "init $r"
  git -C "$d" tag -a v0.1 -m v0.1
  local b
  for b in "$@"; do
    git -C "$d" checkout -q -b "$b" main
    printf '%s\n' "$(tok "$r" "$b")" > "$d/branch-${b//\//_}.txt"
    commit "$d" "$r: work on $b"
  done
  git -C "$d" checkout -q main
}
for r in core-api web-app shared-lib ops-secrets legacy handbook oss-tool; do
  mkrepo "$r" dev feature/x
  git -C "$OUT/$r" tag v0.2-dev dev   # lightweight tag on a non-default branch
done
# monorepo: the ref-level permission subject (Gerrit DENY/BLOCK cases).
mkrepo monorepo dev secret release/1.0
git -C "$OUT/monorepo" tag -a v0.9 -m v0.9 main
git -C "$OUT/monorepo" tag -a v1.0 -m v1.0 release/1.0   # reachable only from release/1.0
git -C "$OUT/monorepo" tag -d v0.1 >/dev/null
# monorepo-child (Gerrit only): same content, child project of monorepo.
cp -R "$OUT/monorepo" "$OUT/monorepo-child"
for r in "$OUT"/*; do echo "$(basename "$r"): $(git -C "$r" for-each-ref --format='%(refname:short)' | tr '\n' ' ')"; done
